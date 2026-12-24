//! CRTC走査線スキャンアウトと各映像レイヤ（GVRAM / TVRAM / Sprite・BG）の合成。

use crate::color;
use crate::devices::gvram::GraphicVram;
use crate::devices::sprite::SpriteBg;
use crate::MAX_SCREEN_WIDTH;

use super::{Bus, Devices, TVRAM_SIZE};

impl Bus {
    /// 現在の映像状態を出力先へ描画し、表示に必要な変換を適用する。
    pub fn render_frame(&self, frame: &mut [u16], width: u32, height: u32, _frame_no: u64) {
        if self.ipl.is_empty() {
            // Phase 0のテストパターンはコアから撤去済み。ROM未読込時は実機同様、
            // CPUを動かさず黒画面を返す。公開自己診断は通常のIPLとして実行する。
            frame.fill(0);
            return;
        }
        for y in 0..height {
            let start = (y * width) as usize;
            self.render_line(&mut frame[start..start + width as usize], width, y);
        }
    }

    /// CRTCが確定した最新のscanoutをMachine側へ渡す。hostの固定60Hzとは
    /// 独立しており、映像frameが未完成なら前回のframebufferを保持する。
    /// 戻り値の3要素目は変更があったY行範囲 `[y_min, y_max]`（無変化なら `None`）。
    pub fn take_scanout(
        &mut self,
        frame: &mut Vec<u16>,
        current_dims: (u32, u32),
    ) -> Option<(u32, u32, Option<(u32, u32)>)> {
        if !std::mem::take(&mut self.frame_boundary_pending) {
            return None;
        }
        let width = self.scanout_width;
        let height = self.scanout_height;
        let length = (width * height) as usize;
        if self.skip_scanout_render && current_dims == (width, height) && frame.len() >= length {
            return Some((width, height, None));
        }
        let dims_changed = current_dims != (width, height) || frame.len() < length;
        if frame.len() < length {
            frame.resize(length, 0);
        }
        if dims_changed {
            frame[..length].copy_from_slice(&self.scanout_frame[..length]);
            return Some((width, height, Some((0, height.saturating_sub(1)))));
        }
        let w = width as usize;
        let mut y_min = u32::MAX;
        let mut y_max = 0u32;
        for y in 0..height {
            let start = (y as usize) * w;
            let end = start + w;
            let src = &self.scanout_frame[start..end];
            let dst = &mut frame[start..end];
            if dst != src {
                dst.copy_from_slice(src);
                y_min = y_min.min(y);
                y_max = y;
            }
        }
        let dirty = (y_min <= y_max).then_some((y_min, y_max));
        Some((width, height, dirty))
    }

    /// 現在の映像状態を出力先へ描画し、表示に必要な変換を適用する。
    pub(super) fn render_scanout_line(&mut self, y: u32) {
        let width = self.scanout_width;
        let start = (y * width) as usize;
        let end = start + width as usize;
        render_line_parts(
            &self.devices,
            &self.gvram,
            &self.tvram,
            &self.sprite_ram,
            &mut self.scanout_frame[start..end],
            width,
            y,
        );
    }

    /// 現在の映像状態を出力先へ描画し、表示に必要な変換を適用する。
    fn render_line(&self, line: &mut [u16], width: u32, y: u32) {
        render_line_parts(
            &self.devices,
            &self.gvram,
            &self.tvram,
            &self.sprite_ram,
            line,
            width,
            y,
        );
    }
}

/// テキストVRAMの1走査線を8ピクセル(1バイト)単位で出力ラインへ直接合成する。
fn overlay_text_scanline(
    tvram: &[u8],
    text_palette: &[u16; 16],
    text_scroll_x: u16,
    text_scroll_y: u16,
    y: u32,
    line: &mut [u16],
) {
    if tvram.len() < TVRAM_SIZE {
        return;
    }
    let text_y = ((y + u32::from(text_scroll_y)) & 1023) as usize;
    let row_base = text_y * 128;
    let p0 = &tvram[row_base..row_base + 128];
    let p1 = &tvram[0x20_000 + row_base..0x20_000 + row_base + 128];
    let p2 = &tvram[0x40_000 + row_base..0x40_000 + row_base + 128];
    let p3 = &tvram[0x60_000 + row_base..0x60_000 + row_base + 128];
    let scroll_x = usize::from(text_scroll_x) & 1023;
    let width = line.len();
    let mut x = 0usize;
    while x < width {
        let tx = (x + scroll_x) & 1023;
        let bx = tx >> 3;
        let bit_offset = tx & 7;
        let span = (8 - bit_offset).min(width - x);
        let b0 = p0[bx];
        let b1 = p1[bx];
        let b2 = p2[bx];
        let b3 = p3[bx];
        if (b0 | b1 | b2 | b3) == 0 {
            x += span;
            continue;
        }
        for i in 0..span {
            let shift = 7 - (bit_offset + i);
            let colour = ((b0 >> shift) & 1)
                | (((b1 >> shift) & 1) << 1)
                | (((b2 >> shift) & 1) << 2)
                | (((b3 >> shift) & 1) << 3);
            if colour != 0 {
                line[x + i] = text_palette[usize::from(colour)];
            }
        }
        x += span;
    }
}

/// 1走査線分の各映像層を出力ラインへ直接合成する。
fn render_line_parts(
    devices: &Devices,
    gvram: &GraphicVram,
    tvram: &[u8],
    sprite_ram: &SpriteBg,
    line: &mut [u16],
    width: u32,
    y: u32,
) {
    let (text_scroll_x, text_scroll_y) = devices.crtc.text_scroll();
    let scrolls = devices.crtc.graphic_scrolls();
    let graphics_enabled = devices.video.graphics_enabled();
    let text_enabled = devices.video.text_enabled();
    let sprites_enabled = devices.video.sprites_enabled() && sprite_ram.display_enabled();
    let special_priority_enabled = devices.video.special_priority_enabled();
    let half_transparency_enabled = devices.video.half_transparency_enabled();
    let graphic_priority = devices.video.layer_priority(0);
    let text_priority = devices.video.layer_priority(1);
    let sprite_priority = devices.video.layer_priority(2);
    let backdrop = devices.video.backdrop_colour();
    let contrast = devices.system.contrast();
    let crtc_h_start = devices.crtc.h_start();
    let crtc_v_start = devices.crtc.v_start();
    let crtc_mode_low = devices.crtc.mode_low();

    if !special_priority_enabled && !half_transparency_enabled {
        // 特殊合成が無効な通常ケースでは、優先順位の低い層（背面）から高い層（前面）へ
        // 走査線単位で直接上書き合成する。毎ピクセルの3層ソートを省ける。
        line.fill(backdrop);
        // rank = priority * 4 + (3 - tie): 値が大きいほど背面、小さいほど前面。
        // 同優先度時は graphics(0) < sprite(1) < text(2) の順で前面になる。
        let mut layers = [
            (0u8, graphic_priority * 4 + 3, graphics_enabled),
            (1u8, sprite_priority * 4 + 2, sprites_enabled),
            (2u8, text_priority * 4 + 1, text_enabled),
        ];
        if layers[0].1 < layers[1].1 {
            layers.swap(0, 1);
        }
        if layers[1].1 < layers[2].1 {
            layers.swap(1, 2);
        }
        if layers[0].1 < layers[1].1 {
            layers.swap(0, 1);
        }
        for (kind, _, enabled) in layers {
            if !enabled {
                continue;
            }
            match kind {
                0 => devices
                    .video
                    .overlay_graphics_scanline(gvram, scrolls, y, line),
                1 => {
                    let mut sprite_line = [0u32; MAX_SCREEN_WIDTH as usize];
                    let active_sprite = &mut sprite_line[..width as usize];
                    sprite_ram.render_scanline_aligned(
                        &devices.video,
                        crtc_h_start,
                        crtc_v_start,
                        crtc_mode_low,
                        true,
                        width,
                        y,
                        active_sprite,
                    );
                    for (dst, &px) in line.iter_mut().zip(active_sprite.iter()) {
                        if px & 0x1_0000 != 0 {
                            *dst = px as u16;
                        }
                    }
                }
                _ => {
                    let text_pal = devices.video.text_palette_16();
                    overlay_text_scanline(tvram, &text_pal, text_scroll_x, text_scroll_y, y, line);
                }
            }
        }
        if contrast < 15 {
            for px in line.iter_mut() {
                *px = color::apply_contrast(*px, contrast);
            }
        }
        return;
    }

    let mut sprite_line = [0u32; MAX_SCREEN_WIDTH as usize];
    if sprites_enabled {
        sprite_ram.render_scanline_aligned(
            &devices.video,
            crtc_h_start,
            crtc_v_start,
            crtc_mode_low,
            true,
            width,
            y,
            &mut sprite_line[..width as usize],
        );
    }
    let text_pal = if text_enabled {
        devices.video.text_palette_16()
    } else {
        [0; 16]
    };
    let text_y = ((y + u32::from(text_scroll_y)) & 1023) as usize;
    let text_row_base = text_y * 128;
    let has_tvram = tvram.len() >= TVRAM_SIZE;
    for x in 0..width {
        let pixel = x as usize;
        let graphic = graphics_enabled
            .then(|| {
                devices
                    .video
                    .graphic_pixel_with_attributes(gvram, scrolls, x, y)
            })
            .flatten();
        let text = if text_enabled && has_tvram {
            let text_x = (x + u32::from(text_scroll_x)) & 1023;
            let byte_in_line = text_row_base + (text_x as usize >> 3);
            let bit = 7 - (text_x as usize & 7);
            let text_color = ((tvram[byte_in_line] >> bit) & 1)
                | (((tvram[0x20_000 + byte_in_line] >> bit) & 1) << 1)
                | (((tvram[0x40_000 + byte_in_line] >> bit) & 1) << 2)
                | (((tvram[0x60_000 + byte_in_line] >> bit) & 1) << 3);
            (text_color != 0).then(|| text_pal[usize::from(text_color)])
        } else {
            None
        };
        let sprite = (sprites_enabled && sprite_line[pixel] & 0x1_0000 != 0)
            .then_some(sprite_line[pixel] as u16);
        let mut front: Option<(u8, u8, u16, bool, bool)> = None;
        let mut behind: Option<(u8, u8, u16, bool, bool)> = None;
        let mut add_layer = |layer: (u8, u8, u16, bool, bool)| {
            let in_front_of =
                |left: &(u8, u8, u16, bool, bool), right: &(u8, u8, u16, bool, bool)| {
                    left.0 < right.0 || left.0 == right.0 && left.1 > right.1
                };
            if front
                .as_ref()
                .is_none_or(|current| in_front_of(&layer, current))
            {
                behind = front;
                front = Some(layer);
            } else if behind
                .as_ref()
                .is_none_or(|current| in_front_of(&layer, current))
            {
                behind = Some(layer);
            }
        };
        if let Some((value, special)) = graphic {
            let priority = if special && special_priority_enabled {
                0
            } else {
                graphic_priority
            };
            let tie = if special && special_priority_enabled {
                3
            } else {
                0
            };
            add_layer((priority, tie, value, true, special));
        }
        if let Some(value) = sprite {
            add_layer((sprite_priority, 1, value, false, false));
        }
        if let Some(value) = text {
            add_layer((text_priority, 2, value, false, false));
        }
        let px = match (front, behind) {
            (Some(front), Some(behind)) if half_transparency_enabled && front.3 && front.4 => {
                color::blend_half(front.2, behind.2)
            }
            (Some(front), None) if half_transparency_enabled && front.3 && front.4 => {
                color::blend_half(front.2, backdrop)
            }
            (Some(front), _) => front.2,
            (None, _) => backdrop,
        };
        line[pixel] = if contrast < 15 {
            color::apply_contrast(px, contrast)
        } else {
            px
        };
    }
}
