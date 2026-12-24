//! スプライト/BG レジスタ、パターンRAM、画素生成。
//!
//! 配置と制御ビットは PX68k `x68k/bg.c` を比較資料としている。

use serde::{Deserialize, Serialize};

use crate::MAX_SCREEN_WIDTH;

use super::video::Video;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct SpriteBg {
    bytes: Vec<u8>,
}

impl Default for SpriteBg {
    /// ハードウェアのリセット直後に相当する既定状態を構築して返す。
    fn default() -> Self {
        Self {
            bytes: vec![0; 0x1_0000],
        }
    }
}

impl SpriteBg {
    /// 対象のメモリまたはレジスタを読み取り、規定の読出し副作用を反映して値を返す。
    pub(crate) fn read(&self, offset: u32) -> u8 {
        self.bytes.get(offset as usize).copied().unwrap_or(0xff)
    }

    /// 対象のメモリまたはレジスタへ値を書き込み、関連する副作用を反映する。
    pub(crate) fn write(&mut self, offset: u32, value: u8) {
        if let Some(byte) = self.bytes.get_mut(offset as usize) {
            *byte = value;
        }
    }

    /// 現在の状態や結果を利用者向けの診断情報として提示する。
    pub(crate) fn diagnostics(&self) -> Vec<(u8, u16, u16, u16, u8)> {
        (0..128)
            .filter_map(|number| {
                let base = number * 8;
                let priority = self.bytes[base + 7] & 3;
                (priority != 0).then(|| {
                    (
                        number as u8,
                        u16::from_be_bytes([self.bytes[base], self.bytes[base + 1]]) & 0x03ff,
                        u16::from_be_bytes([self.bytes[base + 2], self.bytes[base + 3]]) & 0x03ff,
                        u16::from_be_bytes([self.bytes[base + 4], self.bytes[base + 5]]),
                        priority,
                    )
                })
            })
            .collect()
    }

    #[cfg(test)]
    /// 現在のレジスタ値または入力から `pixel` に対応する描画・転送情報を算出して返す。
    pub(crate) fn pixel(&self, video: &Video, x: u32, y: u32) -> Option<u16> {
        if self.bytes[0x808] & 2 == 0 {
            return None;
        }
        // 実機の内部順序: sprite pri1 < BG1 < sprite pri2 < BG0 < sprite pri3。
        let mut result = self.sprite_pixel(video, x, y, 1);
        if self.bytes[0x809] & 8 != 0 {
            result = self.bg_pixel(video, x, y, 1).or(result);
        }
        result = self.sprite_pixel(video, x, y, 2).or(result);
        if self.bytes[0x809] & 1 != 0 {
            result = self.bg_pixel(video, x, y, 0).or(result);
        }
        self.sprite_pixel(video, x, y, 3).or(result)
    }

    /// Sprite/BG内部の優先順で1frameを合成する。bit 16を有効flag、下位16bitを
    /// GRBiとして返し、paletteが黒の不透明pixelも透明色と区別する。
    #[cfg(test)]
    pub(crate) fn render(&self, video: &Video, width: u32, height: u32) -> Vec<u32> {
        let mut frame = vec![0; (width * height) as usize];
        for y in 0..height {
            self.render_scanline(
                video,
                width,
                y,
                &mut frame[(y * width) as usize..][..width as usize],
            );
        }
        frame
    }

    /// スプライト/BG制御レジスタが表示許可になっているかを返す。
    ///
    /// $EB0808 bit 1 が表示許可、$EB0811 bit 1 (768ドット高解像度モード) が立っている間は
    /// 実機 Cynthia ハードウェア仕様どおりスプライト/BG表示を無効化する。
    #[inline]
    pub(crate) fn display_enabled(&self) -> bool {
        self.bytes[0x808] & 2 != 0 && self.bytes[0x811] & 2 == 0
    }

    /// 現在のsprite RAMを用いて1走査線だけを合成する。XSP等がraster IRQで
    /// sprite番号を再利用するため、実フレームの最終状態から全行を描いてはならない。
    #[cfg(test)]
    pub(crate) fn render_scanline(&self, video: &Video, width: u32, y: u32, line: &mut [u32]) {
        self.render_scanline_aligned(video, 0, 0, 0, false, width, y, line);
    }

    /// CRTC の表示開始位置・解像度設定と同期した位置補正 (BG_HAdjust / BG_VLINE) と
    /// Cynthia のスプライト番号優先 (BG_PriBuf) を適用して 1 走査線を合成する。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn render_scanline_aligned(
        &self,
        video: &Video,
        crtc_h_start: u16,
        crtc_v_start: u16,
        crtc_mode_low: u8,
        use_crtc_align: bool,
        width: u32,
        y: u32,
        line: &mut [u32],
    ) {
        line.fill(0);
        if self.bytes.len() < 0x1_0000 || !self.display_enabled() {
            return;
        }
        let (h_adjust, effective_y) = if use_crtc_align {
            let h_disp = self.bytes[0x80d];
            let v_disp = self.bytes[0x80f];
            let bg_res = self.bytes[0x811];
            let h_adj = if h_disp != 0 {
                (i32::from(h_disp) - (i32::from(crtc_h_start) + 4)) * 8
            } else {
                0
            };
            let eff_y = if v_disp != 0 {
                let s1 = (if bg_res & 4 != 0 { 2i32 } else { 1 })
                    - (if bg_res & 16 != 0 { 1 } else { 0 });
                let s2 = (if crtc_mode_low & 4 != 0 { 2i32 } else { 1 })
                    - (if crtc_mode_low & 16 != 0 { 1 } else { 0 });
                let mut vline_bg = ((y as i32) << s1) >> s2;
                if bg_res & 16 == 0 {
                    vline_bg -= (i32::from(v_disp) >> s1) - (i32::from(crtc_v_start) >> s2);
                }
                let bg_vline = (i32::from(v_disp) - i32::from(crtc_v_start))
                    / if bg_res & 4 != 0 { 1 } else { 2 };
                vline_bg - bg_vline
            } else {
                y as i32
            };
            (h_adj, eff_y)
        } else {
            (0, y as i32)
        };

        let (selected, selected_count, pri_mask) = self.selected_sprites(effective_y);
        let selected = &selected[..selected_count];
        let bg_ctrl = self.bytes[0x809];
        // 実機 Cynthia はスプライト番号の小さい方が優先順位(1..3)を越えて常に前面になる。
        let mut pri_buf = [u8::MAX; MAX_SCREEN_WIDTH as usize];
        let pri_slice = &mut pri_buf[..line.len().min(MAX_SCREEN_WIDTH as usize)];
        if pri_mask & (1 << 1) != 0 {
            self.draw_sprites_scanline(
                video,
                width,
                effective_y,
                h_adjust,
                1,
                selected,
                line,
                pri_slice,
            );
        }
        if bg_ctrl & 8 != 0 {
            self.draw_bg_scanline(video, width, effective_y, h_adjust, 1, line);
        }
        if pri_mask & (1 << 2) != 0 {
            self.draw_sprites_scanline(
                video,
                width,
                effective_y,
                h_adjust,
                2,
                selected,
                line,
                pri_slice,
            );
        }
        if bg_ctrl & 1 != 0 {
            self.draw_bg_scanline(video, width, effective_y, h_adjust, 0, line);
        }
        if pri_mask & (1 << 3) != 0 {
            self.draw_sprites_scanline(
                video,
                width,
                effective_y,
                h_adjust,
                3,
                selected,
                line,
                pri_slice,
            );
        }
    }

    /// Cynthiaが1走査線で選択できるのはsprite番号の小さい方から32枚。
    /// priorityはBGとの前後関係であり、この選択順やsprite間の前後関係を変えない。
    fn selected_sprites(&self, yi: i32) -> ([u8; 32], usize, u8) {
        let mut selected = [0u8; 32];
        let mut count = 0;
        let mut pri_mask = 0u8;
        for number in 0..128 {
            let base = number * 8;
            let pri = self.bytes[base + 7] & 3;
            if pri == 0 {
                continue;
            }
            let py = (u16::from_be_bytes([self.bytes[base + 2], self.bytes[base + 3]]) & 0x03ff)
                as i32
                - 16;
            if yi >= py && yi < py + 16 {
                selected[count] = number as u8;
                pri_mask |= 1 << pri;
                count += 1;
                if count == selected.len() {
                    break;
                }
            }
        }
        (selected, count, pri_mask)
    }

    /// 現在の映像状態を出力先へ描画し、表示に必要な変換を適用する。
    #[allow(clippy::too_many_arguments)]
    fn draw_sprites_scanline(
        &self,
        video: &Video,
        width: u32,
        yi: i32,
        h_adjust: i32,
        priority: u8,
        selected: &[u8],
        line: &mut [u32],
        pri_buf: &mut [u8],
    ) {
        let width_i32 = width as i32;
        // 大きいsprite番号から描き、全priorityを通じて小さいsprite番号を前面に保つ。
        for &number in selected.iter().rev() {
            let base = usize::from(number) * 8;
            if self.bytes[base + 7] & 3 != priority {
                continue;
            }
            let raw_x =
                (u16::from_be_bytes([self.bytes[base], self.bytes[base + 1]]) & 0x03ff) as i32;
            let px = ((raw_x + h_adjust) & 0x03ff) - 16;
            if px >= width_i32 || px + 16 <= 0 {
                continue;
            }
            let py = (u16::from_be_bytes([self.bytes[base + 2], self.bytes[base + 3]]) & 0x03ff)
                as i32
                - 16;
            let control = u16::from_be_bytes([self.bytes[base + 4], self.bytes[base + 5]]);
            let pattern = usize::from(control & 0x00ff);
            let palette_high = ((control >> 4) as u8) & 0xf0;
            let flip_x = control & 0x4000 != 0;
            let local_y = yi - py;
            let sy = if control & 0x8000 != 0 {
                15 - local_y
            } else {
                local_y
            } as usize;
            let row_base = 0x8000 + pattern * 128 + sy * 4;
            let start_x = (-px).max(0);
            let end_x = (width_i32 - px).min(16);
            for local_x in start_x..end_x {
                let screen_x = (px + local_x) as usize;
                let sx = if flip_x { 15 - local_x } else { local_x } as usize;
                let address = row_base + ((sx >> 1) & 3) + usize::from(sx >= 8) * 0x40;
                let packed = self.bytes[address];
                let nibble = if sx & 1 == 0 {
                    packed >> 4
                } else {
                    packed & 0x0f
                };
                if nibble != 0 && number <= pri_buf[screen_x] {
                    line[screen_x] = 0x1_0000 | u32::from(video.text_colour(palette_high | nibble));
                    pri_buf[screen_x] = number;
                }
            }
        }
    }

    /// タイル単位でBG1走査線を高速描画する。
    fn draw_bg_scanline(
        &self,
        video: &Video,
        width: u32,
        yi: i32,
        h_adjust: i32,
        plane: usize,
        line: &mut [u32],
    ) {
        let control = self.bytes[0x811];
        let tile_size = if control & 3 == 0 { 8usize } else { 16 };
        let tile_shift = if tile_size == 8 { 3usize } else { 4 };
        let tile_mask = tile_size - 1;
        let coord_mask = if tile_size == 8 { 511usize } else { 1023 };
        let scroll_base = plane * 4;
        let scroll_x = u16::from_be_bytes([
            self.bytes[0x800 + scroll_base],
            self.bytes[0x801 + scroll_base],
        ]) as i32;
        let scroll_y = u16::from_be_bytes([
            self.bytes[0x802 + scroll_base],
            self.bytes[0x803 + scroll_base],
        ]) as i32;
        let sy = (yi + scroll_y).rem_euclid(coord_mask as i32 + 1) as usize;
        let sx_origin = (scroll_x - h_adjust).rem_euclid(coord_mask as i32 + 1) as usize;
        let plane_config = self.bytes[0x809];
        let bg0_map_selected = if plane == 0 {
            plane_config & 0x06 == 0x02
        } else {
            plane_config & 0x30 == 0x10
        };
        let map_row_base =
            (if bg0_map_selected { 0xe000 } else { 0xc000 }) + ((sy >> tile_shift) * 64) * 2;
        let tile_y = sy & tile_mask;

        let width = width as usize;
        let mut x = 0usize;
        while x < width {
            let sx = (x + sx_origin) & coord_mask;
            let tile_x = sx >> tile_shift;
            let start_local_x = sx & tile_mask;
            let span = (tile_size - start_local_x).min(width - x);
            let entry = map_row_base + tile_x * 2;
            let descriptor = u16::from_be_bytes([self.bytes[entry], self.bytes[entry + 1]]);
            let pattern = usize::from(descriptor & 0x00ff);
            let palette_high = ((descriptor >> 4) as u8) & 0xf0;
            let flip_x = descriptor & 0x4000 != 0;
            let local_y = if descriptor & 0x8000 != 0 {
                tile_size - 1 - tile_y
            } else {
                tile_y
            };
            let row_base = if tile_size == 8 {
                0x8000 + pattern * 32 + local_y * 4
            } else {
                0x8000 + pattern * 128 + local_y * 4
            };
            for offset in 0..span {
                let raw_lx = start_local_x + offset;
                let lx = if flip_x {
                    tile_size - 1 - raw_lx
                } else {
                    raw_lx
                };
                let address = if tile_size == 8 {
                    row_base + (lx >> 1)
                } else {
                    row_base + ((lx >> 1) & 3) + usize::from(lx >= 8) * 0x40
                };
                let packed = self.bytes[address];
                let nibble = if lx & 1 == 0 {
                    packed >> 4
                } else {
                    packed & 0x0f
                };
                if nibble != 0 {
                    line[x + offset] =
                        0x1_0000 | u32::from(video.text_colour(palette_high | nibble));
                }
            }
            x += span;
        }
    }

    #[cfg(test)]
    /// 現在のレジスタ値または入力から `sprite_pixel` に対応する描画・転送情報を算出して返す。
    fn sprite_pixel(&self, video: &Video, x: u32, y: u32, priority: u8) -> Option<u16> {
        let mut result = None;
        for number in (0..128).rev() {
            let base = number * 8;
            // 座標レジスタは10bit。上位の未使用bitは描画座標へ混ぜない。
            let px =
                (u16::from_be_bytes([self.bytes[base], self.bytes[base + 1]]) & 0x03ff) as i32 - 16;
            let py = (u16::from_be_bytes([self.bytes[base + 2], self.bytes[base + 3]]) & 0x03ff)
                as i32
                - 16;
            let local_x = x as i32 - px;
            let local_y = y as i32 - py;
            if !(0..16).contains(&local_x) || !(0..16).contains(&local_y) {
                continue;
            }
            let control = u16::from_be_bytes([self.bytes[base + 4], self.bytes[base + 5]]);
            // +6は16bit優先度レジスタで、priorityはbit 1-0、つまり
            // big-endianバス上の下位byte（+7）にある。上位byteを読むと
            // 実ソフトのmove.w #priority,$eb0006を常にpriority 0としてしまう。
            if self.bytes[base + 7] & 3 != priority {
                continue;
            }
            let sx = if control & 0x4000 != 0 {
                15 - local_x
            } else {
                local_x
            } as usize;
            let sy = if control & 0x8000 != 0 {
                15 - local_y
            } else {
                local_y
            } as usize;
            let pattern = usize::from(control & 0x00ff);
            let address = 0x8000 + pattern_address(pattern, 16, sx, sy);
            let packed = self.bytes.get(address).copied().unwrap_or(0);
            let nibble = if sx & 1 == 0 {
                packed >> 4
            } else {
                packed & 0x0f
            };
            if nibble != 0 {
                let palette = ((control >> 4) as u8 & 0xf0) | nibble;
                result = Some(video.text_colour(palette));
            }
        }
        result
    }

    #[cfg(test)]
    /// 現在のレジスタ値または入力から `bg_pixel` に対応する描画・転送情報を算出して返す。
    fn bg_pixel(&self, video: &Video, x: u32, y: u32, plane: usize) -> Option<u16> {
        let control = self.bytes[0x811];
        let tile_size = if control & 3 == 0 { 8usize } else { 16 };
        let mask = if tile_size == 8 { 511u32 } else { 1023 };
        let scroll_base = plane * 4;
        let scroll_x = u16::from_be_bytes([
            self.bytes[0x800 + scroll_base],
            self.bytes[0x801 + scroll_base],
        ]) as u32;
        let scroll_y = u16::from_be_bytes([
            self.bytes[0x802 + scroll_base],
            self.bytes[0x803 + scroll_base],
        ]) as u32;
        let sx = (x + scroll_x) & mask;
        let sy = (y + scroll_y) & mask;
        let plane_config = self.bytes[0x809];
        let bg0_map_selected = if plane == 0 {
            plane_config & 0x06 == 0x02
        } else {
            plane_config & 0x30 == 0x10
        };
        let map_base = if bg0_map_selected { 0xe000 } else { 0xc000 };
        let tiles_per_row = 64;
        let entry =
            map_base + ((sy as usize / tile_size) * tiles_per_row + sx as usize / tile_size) * 2;
        let descriptor = u16::from_be_bytes([
            self.bytes.get(entry).copied().unwrap_or(0),
            self.bytes.get(entry + 1).copied().unwrap_or(0),
        ]);
        let mut local_x = sx as usize % tile_size;
        let mut local_y = sy as usize % tile_size;
        if descriptor & 0x4000 != 0 {
            local_x = tile_size - 1 - local_x;
        }
        if descriptor & 0x8000 != 0 {
            local_y = tile_size - 1 - local_y;
        }
        let pattern = usize::from(descriptor & 0x00ff);
        let address = 0x8000 + pattern_address(pattern, tile_size, local_x, local_y);
        let packed = self.bytes.get(address).copied().unwrap_or(0);
        let nibble = if local_x & 1 == 0 {
            packed >> 4
        } else {
            packed & 0x0f
        };
        (nibble != 0).then(|| {
            let palette = ((descriptor >> 4) as u8 & 0xf0) | nibble;
            video.text_colour(palette)
        })
    }
}

#[cfg(test)]
/// 現在のレジスタ値または入力から `pattern_address` に対応する描画・転送情報を算出して返す。
fn pattern_address(pattern: usize, tile_size: usize, x: usize, y: usize) -> usize {
    if tile_size == 8 {
        pattern * 32 + y * 4 + x / 2
    } else {
        pattern * 128 + y * 4 + (x / 2 & 3) + usize::from(x >= 8) * 0x40
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// `sprite_pattern_uses_text_palette` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn sprite_pattern_uses_text_palette() {
        let mut video = Video::default();
        video.write(0x200 + 2, 0x07);
        video.write(0x200 + 3, 0xc0);
        let mut sprites = SpriteBg::default();
        sprites.write(0, 0);
        sprites.write(1, 16);
        sprites.write(2, 0);
        sprites.write(3, 16);
        sprites.write(7, 1);
        sprites.write(0x8000, 0x10);
        sprites.write(0x808, 2);
        assert_eq!(sprites.pixel(&video, 0, 0), Some(0x07c0));
    }

    #[test]
    /// `bg_planes_and_sprite_priorities_follow_hardware_order` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn bg_planes_and_sprite_priorities_follow_hardware_order() {
        let mut video = Video::default();
        for (index, colour) in [(1usize, 0x1111u16), (2, 0x2222), (3, 0x3333)] {
            let offset = 0x200 + index * 2;
            let [high, low] = colour.to_be_bytes();
            video.write(offset as u32, high);
            video.write(offset as u32 + 1, low);
        }
        let mut ram = SpriteBg::default();
        ram.write(0x808, 2);
        ram.write(0x809, 0x19); // BG0 and BG1, BG1 map at 0x6000
        ram.write(0xc000, 0);
        ram.write(0xc001, 2);
        ram.write(0xe000, 0);
        ram.write(0xe001, 1);
        ram.write(0x8020, 0x10);
        ram.write(0x8040, 0x20);
        assert_eq!(ram.pixel(&video, 0, 0), Some(0x2222), "BG0 overlays BG1");

        ram.write(0, 0);
        ram.write(1, 16);
        ram.write(2, 0);
        ram.write(3, 16);
        ram.write(4, 0);
        ram.write(5, 3);
        ram.write(7, 3);
        ram.write(0x8180, 0x30);
        assert_eq!(
            ram.pixel(&video, 0, 0),
            Some(0x3333),
            "priority 3 sprite is top"
        );
    }

    #[test]
    /// `sprite_priority_uses_low_byte_of_the_word_register` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn sprite_priority_uses_low_byte_of_the_word_register() {
        let mut video = Video::default();
        video.write(0x202, 0x07);
        video.write(0x203, 0xc0);
        let mut sprites = SpriteBg::default();
        sprites.write(1, 16);
        sprites.write(3, 16);
        sprites.write(0x8000, 0x10);
        sprites.write(0x808, 2);

        sprites.write(6, 3);
        assert_eq!(sprites.pixel(&video, 0, 0), None);
        sprites.write(6, 0);
        sprites.write(7, 3);
        assert_eq!(sprites.pixel(&video, 0, 0), Some(0x07c0));
    }

    #[test]
    /// `sprite_coordinates_are_ten_bit_registers` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn sprite_coordinates_are_ten_bit_registers() {
        let mut video = Video::default();
        video.write(0x202, 0x07);
        video.write(0x203, 0xc0);
        let mut sprites = SpriteBg::default();
        sprites.write(0, 0xfc);
        sprites.write(1, 16);
        sprites.write(2, 0xfc);
        sprites.write(3, 16);
        sprites.write(7, 3);
        sprites.write(0x8000, 0x10);
        sprites.write(0x808, 2);
        assert_eq!(sprites.pixel(&video, 0, 0), Some(0x07c0));
    }

    #[test]
    /// `scanline_selects_only_the_first_32_sprite_numbers` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn scanline_selects_only_the_first_32_sprite_numbers() {
        let mut video = Video::default();
        video.write(0x202, 0x07);
        video.write(0x203, 0xc0);
        let mut sprites = SpriteBg::default();
        sprites.write(0x808, 2);
        sprites.write(0x8080, 0x10); // pattern 1だけを不透明にする
        for number in 0..33 {
            let base = number * 8;
            sprites.write(base + 1, 16);
            sprites.write(base + 3, 16);
            sprites.write(base + 5, u8::from(number == 32));
            sprites.write(base + 7, 3);
        }

        let mut line = [0u32; 1];
        sprites.render_scanline(&video, 1, 0, &mut line);
        assert_eq!(line[0], 0, "sprite 32 is outside the horizontal limit");

        sprites.write(7, 0);
        sprites.render_scanline(&video, 1, 0, &mut line);
        assert_eq!(line[0], 0x1_07c0, "a free slot admits sprite 32");
    }

    #[test]
    /// `frame_renderer_matches_pixel_renderer_and_keeps_opaque_black` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn frame_renderer_matches_pixel_renderer_and_keeps_opaque_black() {
        let mut video = Video::default();
        video.write(0x202, 0x07);
        video.write(0x203, 0xc0);
        let mut sprites = SpriteBg::default();
        sprites.write(1, 16);
        sprites.write(3, 16);
        sprites.write(7, 3);
        sprites.write(0x8000, 0x12);
        sprites.write(0x808, 2);
        let frame = sprites.render(&video, 2, 1);
        for x in 0..2 {
            assert_eq!(
                (frame[x] & 0x1_0000 != 0).then_some(frame[x] as u16),
                sprites.pixel(&video, x as u32, 0)
            );
        }

        video.write(0x202, 0);
        video.write(0x203, 0);
        let frame = sprites.render(&video, 1, 1);
        assert_eq!(frame[0], 0x1_0000, "palette black remains opaque");
    }

    #[test]
    /// `bg1_remains_visible_in_16_pixel_mode_and_txsel_is_exact` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn bg1_remains_visible_in_16_pixel_mode_and_txsel_is_exact() {
        let mut video = Video::default();
        video.write(0x202, 0x11);
        video.write(0x203, 0x11);
        video.write(0x204, 0x22);
        video.write(0x205, 0x22);
        let mut sprites = SpriteBg::default();
        sprites.write(0x808, 2);
        sprites.write(0x809, 0x08); // BG1 enable, BG1 map selected
        sprites.write(0x811, 1); // 16x16 mode
        sprites.write(0xc001, 1);
        sprites.write(0x8080, 0x10);
        assert_eq!(sprites.render(&video, 1, 1)[0], 0x1_1111);

        sprites.write(0x809, 0x18); // BG1 TXSEL=01: BG0 map selected
        sprites.write(0xe001, 2);
        sprites.write(0x8100, 0x20);
        assert_eq!(sprites.render(&video, 1, 1)[0], 0x1_2222);

        sprites.write(0x809, 0x28); // TXSEL=10 is not the BG0 map
        assert_eq!(sprites.render(&video, 1, 1)[0], 0x1_1111);
    }

    #[test]
    /// タイル単位BG描画がピクセル単位参照実装と8x8/16x16・スクロール・反転で一致することを検証する。
    fn tile_bg_scanline_matches_pixel_renderer_for_all_modes() {
        let mut video = Video::default();
        for idx in 1..16usize {
            let colour = (idx as u16) * 0x0842;
            let [hi, lo] = colour.to_be_bytes();
            video.write((0x200 + idx * 2) as u32, hi);
            video.write((0x200 + idx * 2 + 1) as u32, lo);
        }
        let mut sprites = SpriteBg::default();
        sprites.write(0x808, 2);
        sprites.write(0x809, 0x19); // BG0 + BG1
        for i in 0..512u32 {
            sprites.write(0x8000 + i, ((i * 37 + 13) & 0xff) as u8);
        }
        for tile in 0..64u32 {
            let desc = ((tile & 3) << 14) | ((tile & 3) as u32);
            sprites.write(0xc000 + tile * 2, (desc >> 8) as u8);
            sprites.write(0xc000 + tile * 2 + 1, (desc & 0xff) as u8);
            sprites.write(0xe000 + tile * 2, ((desc ^ 0xc000) >> 8) as u8);
            sprites.write(0xe000 + tile * 2 + 1, ((desc + 1) & 0xff) as u8);
        }
        for mode in [0u8, 1u8] {
            sprites.write(0x811, mode);
            for (sx, sy) in [(0u16, 0u16), (3, 5), (13, 19), (509, 507)] {
                sprites.write(0x800, (sx >> 8) as u8);
                sprites.write(0x801, sx as u8);
                sprites.write(0x802, (sy >> 8) as u8);
                sprites.write(0x803, sy as u8);
                let mut line = [0u32; 64];
                sprites.render_scanline(&video, 64, 7, &mut line);
                for x in 0..64u32 {
                    let expected = sprites.pixel(&video, x, 7);
                    let actual = (line[x as usize] & 0x1_0000 != 0).then_some(line[x as usize] as u16);
                    assert_eq!(actual, expected, "mode={mode} sx={sx} sy={sy} x={x}");
                }
            }
        }
    }

    #[test]
    /// Cynthia のスプライト番号優先 (BG_PriBuf)、CRTC位置補正 (BG_HAdjust/BG_VLINE)、768ドット無効化を検証する。
    fn cynthia_sprite_number_priority_and_crtc_alignment_match_hardware() {
        let mut video = Video::default();
        video.write(0x202, 0x11);
        video.write(0x203, 0x11);
        video.write(0x204, 0x22);
        video.write(0x205, 0x22);

        let mut sprites = SpriteBg::default();
        sprites.write(0x808, 2);
        // Sprite 0: pri=1, color 1 at (0, 0)
        sprites.write(1, 16);
        sprites.write(3, 16);
        sprites.write(5, 0);
        sprites.write(7, 1);
        // Sprite 10: pri=3 (higher pri vs BG, but larger sprite number!), color 2 at (0, 0)
        let s10 = 10 * 8;
        sprites.write(s10 + 1, 16);
        sprites.write(s10 + 3, 16);
        sprites.write(s10 + 5, 1);
        sprites.write(s10 + 7, 3);
        sprites.write(0x8000, 0x10); // pattern 0 -> palette 1
        sprites.write(0x8080, 0x20); // pattern 1 -> palette 2

        let mut line = [0u32; 32];
        sprites.render_scanline(&video, 32, 0, &mut line);
        assert_eq!(
            line[0], 0x1_1111,
            "lower sprite number wins over higher sprite priority"
        );

        // CRTC h_start=18, BG_HDisp=23 -> BG_HAdjust = (23 - (18 + 4)) * 8 = +8px
        sprites.write(0x80d, 23);
        sprites.write(0x80f, 40);
        sprites.write(0x811, 0x10);
        sprites.render_scanline_aligned(&video, 18, 40, 0x11, true, 32, 0, &mut line);
        assert_eq!(line[0], 0);
        assert_eq!(line[8], 0x1_1111);

        // $EB0811 bit 1 (768ドットモード) が立つとスプライト表示は無効化される。
        sprites.write(0x811, 0x12);
        assert!(!sprites.display_enabled());
    }
}
