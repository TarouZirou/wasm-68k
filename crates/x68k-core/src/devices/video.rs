//! パレット、色モード、グラフィックプレーン合成を行うビデオ制御回路。

use serde::{Deserialize, Serialize};

use super::gvram::GraphicVram;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Video {
    palette_bytes: Vec<u8>,
    registers: [u8; 6],
    /// `palette_bytes` をホスト endian の u16 へ展開したキャッシュ。
    #[serde(skip, default = "default_palette_cache")]
    palette_cache: Box<[u16; 512]>,
}

fn default_palette_cache() -> Box<[u16; 512]> {
    Box::new([0; 512])
}

impl Default for Video {
    /// ハードウェアのリセット直後に相当する既定状態を構築して返す。
    fn default() -> Self {
        Self {
            palette_bytes: vec![0; 1024],
            registers: [0; 6],
            palette_cache: default_palette_cache(),
        }
    }
}

impl Video {
    /// 対象のメモリまたはレジスタを読み取り、規定の読出し副作用を反映して値を返す。
    pub(crate) fn read(&self, offset: u32) -> u8 {
        match offset {
            0..=0x3ff => self.palette_bytes[offset as usize],
            0x400..=0x401 => self.registers[(offset - 0x400) as usize],
            0x500..=0x501 => self.registers[2 + (offset - 0x500) as usize],
            0x600..=0x601 => self.registers[4 + (offset - 0x600) as usize],
            _ => 0xff,
        }
    }

    /// 対象のメモリまたはレジスタへ値を書き込み、関連する副作用を反映する。
    pub(crate) fn write(&mut self, offset: u32, value: u8) {
        match offset {
            0..=0x3ff => {
                let idx = offset as usize;
                self.palette_bytes[idx] = value;
                let entry = idx >> 1;
                let base = entry << 1;
                self.palette_cache[entry] =
                    u16::from_be_bytes([self.palette_bytes[base], self.palette_bytes[base + 1]]);
            }
            0x400..=0x401 => self.registers[(offset - 0x400) as usize] = value,
            0x500..=0x501 => self.registers[2 + (offset - 0x500) as usize] = value,
            0x600..=0x601 => self.registers[4 + (offset - 0x600) as usize] = value,
            _ => {}
        }
    }

    /// デシリアライズ直後に `palette_bytes` からパレットキャッシュを再構築する。
    pub(crate) fn rebuild_palette_cache(&mut self) {
        for (entry, pair) in self
            .palette_cache
            .iter_mut()
            .zip(self.palette_bytes.chunks_exact(2))
        {
            *entry = u16::from_be_bytes([pair[0], pair[1]]);
        }
    }

    /// テキストパレット0..16をキャッシュから一括コピーする。
    #[inline]
    pub(crate) fn text_palette_16(&self) -> [u16; 16] {
        let mut table = [0u16; 16];
        table.copy_from_slice(&self.palette_cache[256..272]);
        table
    }

    /// グラフィックVRAM層が現在表示許可されているかを返す。
    pub(crate) fn graphics_enabled(&self) -> bool {
        self.registers[5] & 0x1f != 0
    }

    /// テキストVRAM層が現在表示許可されているかを返す。
    pub(crate) fn text_enabled(&self) -> bool {
        self.registers[5] & 0x20 != 0
    }

    /// スプライト/BG層が現在表示許可されているかを返す。
    pub(crate) fn sprites_enabled(&self) -> bool {
        self.registers[5] & 0x40 != 0
    }

    #[cfg(test)]
    /// 現在のレジスタ値または入力から `graphic_pixel` に対応する描画・転送情報を算出して返す。
    fn graphic_pixel(
        &self,
        vram: &GraphicVram,
        scroll: [[u16; 2]; 4],
        x: u32,
        y: u32,
    ) -> Option<u16> {
        self.graphic_pixel_with_attributes(vram, scroll, x, y)
            .map(|sample| sample.0)
    }

    /// グラフィックVRAMの画素値と特殊合成属性を現在の色モードに従って取得する。
    pub(crate) fn graphic_pixel_with_attributes(
        &self,
        vram: &GraphicVram,
        scroll: [[u16; 2]; 4],
        x: u32,
        y: u32,
    ) -> Option<(u16, bool)> {
        match self.registers[1] & 3 {
            0 => self.pixel_16(vram, scroll, x, y),
            1 | 2 => self.pixel_256(vram, scroll, x, y),
            _ => self.pixel_65536(vram, scroll, x, y),
        }
    }

    /// 現在のレジスタ値または入力から `text_colour` に対応する描画・転送情報を算出して返す。
    #[inline]
    pub(crate) fn text_colour(&self, index: u8) -> u16 {
        self.palette_cache[256 + usize::from(index)]
    }

    /// 全表示layerが透明な画素へ出るgraphics palette 0（backdrop）。
    #[inline]
    pub(crate) fn backdrop_colour(&self) -> u16 {
        self.palette_cache[0]
    }

    /// 特殊合成なし（通常時）に1走査線分のグラフィック層を出力ラインへ直接上書き合成する。
    pub(crate) fn overlay_graphics_scanline(
        &self,
        vram: &GraphicVram,
        scroll: [[u16; 2]; 4],
        y: u32,
        line: &mut [u16],
    ) {
        let palette = &self.palette_cache;
        match self.registers[1] & 3 {
            0 => {
                // 16色モード: 有効プレーンを背面から前面へ順に上書きする。
                let enable = self.registers[5];
                let pri = self.registers[3];
                for rank in (0..4).rev() {
                    if enable & (1 << rank) == 0 {
                        continue;
                    }
                    let plane = ((pri >> (rank * 2)) & 3) as usize;
                    let sx_base = usize::from(scroll[plane][0]);
                    let row = vram.row(y + u32::from(scroll[plane][1]));
                    match plane {
                        0 => {
                            for (x, dst) in line.iter_mut().enumerate() {
                                let index = row[((x + sx_base) & 511) * 2] & 0x0f;
                                if index != 0 {
                                    *dst = palette[usize::from(index)];
                                }
                            }
                        }
                        1 => {
                            for (x, dst) in line.iter_mut().enumerate() {
                                let index = row[((x + sx_base) & 511) * 2] >> 4;
                                if index != 0 {
                                    *dst = palette[usize::from(index)];
                                }
                            }
                        }
                        2 => {
                            for (x, dst) in line.iter_mut().enumerate() {
                                let index = row[((x + sx_base) & 511) * 2 + 1] & 0x0f;
                                if index != 0 {
                                    *dst = palette[usize::from(index)];
                                }
                            }
                        }
                        _ => {
                            for (x, dst) in line.iter_mut().enumerate() {
                                let index = row[((x + sx_base) & 511) * 2 + 1] >> 4;
                                if index != 0 {
                                    *dst = palette[usize::from(index)];
                                }
                            }
                        }
                    }
                }
            }
            1 | 2 => {
                // 256色モード
                let enable = self.registers[5];
                let page0_priority = self.registers[3] & 3;
                let page1_priority = (self.registers[3] >> 4) & 3;
                let order = if page0_priority <= page1_priority {
                    [1usize, 0]
                } else {
                    [0usize, 1]
                };
                for page in order {
                    let mask = if page == 0 { 1 } else { 4 };
                    if enable & mask == 0 {
                        continue;
                    }
                    let sx0 = usize::from(scroll[page * 2][0]);
                    let row0 = vram.row(y + u32::from(scroll[page * 2][1]));
                    let sx1 = usize::from(scroll[page * 2 + 1][0]);
                    let row1 = vram.row(y + u32::from(scroll[page * 2 + 1][1]));
                    let byte_off = page;
                    for (x, dst) in line.iter_mut().enumerate() {
                        let low = row0[((x + sx0) & 511) * 2 + byte_off];
                        let high = row1[((x + sx1) & 511) * 2 + byte_off];
                        let index = (low & 0x0f) | (high & 0xf0);
                        if index != 0 {
                            *dst = palette[usize::from(index)];
                        }
                    }
                }
            }
            _ => {
                // 65536色直接色モード
                if self.registers[5] & 0x0f == 0 {
                    return;
                }
                let sx_base = usize::from(scroll[0][0]);
                let row = vram.row(y + u32::from(scroll[0][1]));
                for (x, dst) in line.iter_mut().enumerate() {
                    let off = ((x + sx_base) & 511) * 2;
                    let colour = u16::from_be_bytes([row[off + 1], row[off]]);
                    if colour != 0 {
                        *dst = colour;
                    }
                }
            }
        }
    }

    /// 現在のレジスタ値または入力から `layer_priority` に対応する描画・転送情報を算出して返す。
    pub(crate) fn layer_priority(&self, layer: usize) -> u8 {
        let priority = match layer {
            0 => self.registers[2] & 3,
            1 => (self.registers[2] >> 2) & 3,
            _ => (self.registers[2] >> 4) & 3,
        };
        priority.min(2)
    }

    /// 半透明特殊合成が現在有効かを返す。
    pub(crate) fn half_transparency_enabled(&self) -> bool {
        self.registers[4] & 0x5d == 0x1c
    }

    /// 特殊優先順位合成が現在有効かを返す。
    pub(crate) fn special_priority_enabled(&self) -> bool {
        self.registers[4] & 0x5c == 0x14
    }

    /// `special_pixel` の条件が現在成立しているかを、副作用なく判定して返す。
    fn special_pixel(&self, index: u16) -> bool {
        (self.half_transparency_enabled() || self.special_priority_enabled()) && index & 1 != 0
    }

    /// 16色モードのプレーン優先順位に従いグラフィック画素を合成する。
    fn pixel_16(
        &self,
        vram: &GraphicVram,
        scroll: [[u16; 2]; 4],
        x: u32,
        y: u32,
    ) -> Option<(u16, bool)> {
        let mut colour = 0;
        for rank in (0..4).rev() {
            if self.registers[5] & (1 << rank) == 0 {
                continue;
            }
            let plane = ((self.registers[3] >> (rank * 2)) & 3) as usize;
            let px = x + u32::from(scroll[plane][0]);
            let py = y + u32::from(scroll[plane][1]);
            let (low, high) = vram.word(px, py);
            let index = match plane {
                0 => low & 0x0f,
                1 => low >> 4,
                2 => high & 0x0f,
                _ => high >> 4,
            };
            if index != 0 {
                colour = index;
            }
        }
        (colour != 0).then(|| {
            let special = self.special_pixel(u16::from(colour));
            let index = if special { colour & !1 } else { colour };
            (self.palette(usize::from(index)), special)
        })
    }

    /// 256色モードのプレーン組合せからパレット番号を復元する。
    fn pixel_256(
        &self,
        vram: &GraphicVram,
        scroll: [[u16; 2]; 4],
        x: u32,
        y: u32,
    ) -> Option<(u16, bool)> {
        let mut colour = 0;
        let page0_priority = self.registers[3] & 3;
        let page1_priority = (self.registers[3] >> 4) & 3;
        let order = if page0_priority <= page1_priority {
            [1usize, 0]
        } else {
            [0usize, 1]
        };
        for page in order {
            let enable = if page == 0 { 1 } else { 4 };
            if self.registers[5] & enable == 0 {
                continue;
            }
            let first = vram.word(
                x + u32::from(scroll[page * 2][0]),
                y + u32::from(scroll[page * 2][1]),
            );
            let second = vram.word(
                x + u32::from(scroll[page * 2 + 1][0]),
                y + u32::from(scroll[page * 2 + 1][1]),
            );
            let (low, high) = if page == 0 {
                (first.0, second.0)
            } else {
                (first.1, second.1)
            };
            let index = (low & 0x0f) | (high & 0xf0);
            if index != 0 {
                colour = index;
            }
        }
        (colour != 0).then(|| {
            let special = self.special_pixel(u16::from(colour));
            let index = if special { colour & !1 } else { colour };
            (self.palette(usize::from(index)), special)
        })
    }

    /// 65536色モードの4プレーンから16bit GRBi画素を復元する。
    fn pixel_65536(
        &self,
        vram: &GraphicVram,
        scroll: [[u16; 2]; 4],
        x: u32,
        y: u32,
    ) -> Option<(u16, bool)> {
        if self.registers[5] & 0x0f == 0 {
            return None;
        }
        let (low, high) = vram.word(x + u32::from(scroll[0][0]), y + u32::from(scroll[0][1]));
        let colour = u16::from_be_bytes([high, low]);
        (colour != 0).then(|| {
            let special = self.special_pixel(colour);
            (if special { colour & !1 } else { colour }, special)
        })
    }

    /// 現在のレジスタ値または入力から `palette` に対応する描画・転送情報を算出して返す。
    #[inline]
    fn palette(&self, index: usize) -> u16 {
        self.palette_cache[index]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// `palette_and_direct_colour_modes_emit_grbi` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn palette_and_direct_colour_modes_emit_grbi() {
        let mut video = Video::default();
        let mut vram = GraphicVram::default();
        video.write(2, 0x07);
        video.write(3, 0xc0);
        video.write(0x401, 0);
        video.write(0x501, 0);
        video.write(0x601, 1);
        vram.write(1, 1, 0);
        assert_eq!(video.graphic_pixel(&vram, [[0; 2]; 4], 0, 0), Some(0x07c0));
    }

    #[test]
    /// `graphics_palette_zero_is_the_backdrop_colour` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn graphics_palette_zero_is_the_backdrop_colour() {
        let mut video = Video::default();
        video.write(0, 0x68);
        video.write(1, 0x4e);
        assert_eq!(video.backdrop_colour(), 0x684e);
    }

    #[test]
    /// `mode_256_combines_nibbles_from_each_page_byte` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn mode_256_combines_nibbles_from_each_page_byte() {
        let mut video = Video::default();
        let mut vram = GraphicVram::default();
        video.write(0x401, 1); // 256 colours
        video.write(0x501, 0x20); // GRP0 above GRP1
        video.write(0x601, 0x05); // both 256-colour pages enabled
        video.write(0x14a, 0x12); // palette 0xa5
        video.write(0x14b, 0x34);
        vram.write(1, 0xa5, 1);
        vram.write(0x80001, 0x3c, 1);
        assert_eq!(video.graphic_pixel(&vram, [[0; 2]; 4], 0, 0), Some(0x1234));
    }

    #[test]
    /// `layer_priority_three_is_same_as_lowest_priority_two` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn layer_priority_three_is_same_as_lowest_priority_two() {
        let mut video = Video::default();
        video.write(0x500, 0x3b);
        assert_eq!(video.layer_priority(0), 2);
        assert_eq!(video.layer_priority(1), 2);
        assert_eq!(video.layer_priority(2), 2);
    }

    #[test]
    /// `special_modes_only_mark_pixels_with_low_bit_set` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn special_modes_only_mark_pixels_with_low_bit_set() {
        let mut video = Video::default();
        let mut vram = GraphicVram::default();
        video.write(0x401, 3);
        video.write(0x601, 1);
        video.write(0x600, 0x1c);
        vram.write(0, 0x12, 8);
        vram.write(1, 0x35, 8);
        assert_eq!(
            video.graphic_pixel_with_attributes(&vram, [[0; 2]; 4], 0, 0),
            Some((0x1234, true))
        );
        video.write(0x600, 0);
        assert_eq!(
            video.graphic_pixel_with_attributes(&vram, [[0; 2]; 4], 0, 0),
            Some((0x1235, false))
        );
    }
}
