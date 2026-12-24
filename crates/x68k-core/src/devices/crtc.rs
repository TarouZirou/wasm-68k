//! X68000 CRTC のタイミング・スクロール・ラスタコピー状態。
//!
//! レジスタ配置と演算は PX68k `x68k/crtc.c` を比較資料としている。

use serde::{Deserialize, Serialize};

pub(crate) const SIGNAL_HSYNC: u8 = 1 << 0;
pub(crate) const SIGNAL_RASTER: u8 = 1 << 1;
pub(crate) const SIGNAL_VDISP_START: u8 = 1 << 2;
pub(crate) const SIGNAL_VDISP_END: u8 = 1 << 3;
/// 可視領域の最終走査線を終え、1frameのscanoutが確定した。
pub(crate) const SIGNAL_FRAME_BOUNDARY: u8 = 1 << 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Crtc {
    regs: Vec<u8>,
    mode: u8,
    width: u16,
    height: u16,
    h_start: u16,
    h_end: u16,
    v_start: u16,
    v_end: u16,
    v_total: u16,
    raster_line: u16,
    current_line: u16,
    text_scroll: [u16; 2],
    graphic_scroll: [[u16; 2]; 4],
    raster_copy_armed: [bool; 2],
}

impl Default for Crtc {
    /// ハードウェアのリセット直後に相当する既定状態を構築して返す。
    fn default() -> Self {
        Self {
            regs: vec![0; 48],
            mode: 0,
            width: 768,
            height: 512,
            h_start: 28,
            h_end: 124,
            v_start: 40,
            v_end: 552,
            v_total: 568,
            raster_line: 0,
            current_line: 0,
            text_scroll: [0; 2],
            graphic_scroll: [[0; 2]; 4],
            raster_copy_armed: [false; 2],
        }
    }
}

impl Crtc {
    /// 対象のメモリまたはレジスタを読み取り、規定の読出し副作用を反映して値を返す。
    pub(crate) fn read(&self, offset: u32) -> u8 {
        if offset < 0x400 {
            let register = (offset & 0x3f) as usize;
            if (0x28..=0x2b).contains(&register) {
                return self.regs[register];
            }
        } else if offset == 0x481 {
            return self.mode;
        }
        0
    }

    /// レジスタを書き、GVRAM fast-clearが要求された場合は保持するbit maskを返す。
    pub(crate) fn write(&mut self, offset: u32, value: u8, tvram: &mut [u8]) -> Option<u16> {
        if offset < 0x400 {
            let register = (offset & 0x3f) as usize;
            if register >= self.regs.len() || self.regs[register] == value {
                return None;
            }
            self.regs[register] = value;
            self.recalculate(register);
            if register == 0x2c || register == 0x2d {
                self.raster_copy_armed[register - 0x2c] = true;
                if self.mode & 8 != 0 && self.raster_copy_armed[1] {
                    self.raster_copy(tvram);
                }
            }
        } else if offset == 0x481 {
            self.mode = value | (self.mode & 2);
            if self.mode & 8 != 0 {
                self.raster_copy(tvram);
            }
            if self.mode & 2 != 0 {
                const MASKS: [u16; 16] = [
                    0xffff, 0xfff0, 0xff0f, 0xff00, 0xf0ff, 0xf0f0, 0xf00f, 0xf000, 0x0fff, 0x0ff0,
                    0x0f0f, 0x0f00, 0x00ff, 0x00f0, 0x000f, 0x0000,
                ];
                self.mode &= !2;
                return Some(MASKS[usize::from(self.regs[0x2b] & 0x0f)]);
            }
        }
        None
    }

    /// CRTCを次の走査線へ進め、発生した信号のビットマスクをヒープ確保なしで返す。
    #[inline]
    pub(crate) fn next_scanline(&mut self) -> u8 {
        self.current_line = (self.current_line + 1) % self.v_total.max(1);
        let mut signals = SIGNAL_HSYNC;
        if self.current_line == self.raster_line {
            signals |= SIGNAL_RASTER;
        }
        if self.current_line == self.v_start {
            signals |= SIGNAL_VDISP_START;
        }
        if self.current_line == self.v_end {
            signals |= SIGNAL_VDISP_END;
        }
        let boundary_line = if self.v_end < self.v_total {
            self.v_end
        } else {
            0
        };
        if self.current_line == boundary_line {
            signals |= SIGNAL_FRAME_BOUNDARY;
        }
        signals
    }

    /// 現在のCRTC走査線が出力framebufferのどの行に対応するかを返す。
    /// 低解像度の縦二重化では同じscanlineを2行へ、高解像度の間引きでは
    /// 偶数scanlineだけを1行へ写す。
    pub(crate) fn visible_output_lines(&self) -> [Option<u32>; 2] {
        if !(self.v_start..self.v_end).contains(&self.current_line) {
            return [None, None];
        }
        let line = u32::from(self.current_line - self.v_start);
        match self.regs[0x29] & 0x14 {
            // 31kHz/256-lineでは奇数raw scanline側で1行を確定する。
            // PX68kのCRTC_VStep=1経路も同じedgeを採用している。
            0x10 if self.current_line & 1 != 0 => [Some(line / 2), None],
            0x10 => [None, None],
            0x04 => [Some(line * 2), Some(line * 2 + 1)],
            _ => [Some(line), None],
        }
    }

    /// `at_visible_start` の条件が現在成立しているかを、副作用なく判定して返す。
    pub(crate) fn at_visible_start(&self) -> bool {
        self.current_line == self.v_start
    }

    /// CRTCレジスタから確定した現在の論理解像度を返す。
    pub(crate) fn dimensions(&self) -> (u32, u32) {
        (u32::from(self.width), u32::from(self.height))
    }

    /// 現在のレジスタ値または入力から `text_scroll` に対応する描画・転送情報を算出して返す。
    pub(crate) fn text_scroll(&self) -> (u16, u16) {
        (self.text_scroll[0], self.text_scroll[1])
    }

    /// 現在のレジスタ値または入力から `graphic_scrolls` に対応する描画・転送情報を算出して返す。
    pub(crate) fn graphic_scrolls(&self) -> [[u16; 2]; 4] {
        self.graphic_scroll
    }

    /// 現在のレジスタ値または入力から `memory_mode` に対応する描画・転送情報を算出して返す。
    pub(crate) fn memory_mode(&self) -> u8 {
        self.regs[0x28]
    }

    /// CRTC R02 (水平表示開始位置) を返す。Cynthia スプライト/BG 水平位置補正に使用する。
    #[inline]
    pub(crate) fn h_start(&self) -> u16 {
        self.h_start
    }

    /// CRTC R06 (垂直表示開始位置) を返す。Cynthia スプライト/BG 垂直位置補正に使用する。
    #[inline]
    pub(crate) fn v_start(&self) -> u16 {
        self.v_start
    }

    /// CRTC R20 下位バイト ($E80029: 水平/垂直解像度・31kHzフラグ) を返す。
    #[inline]
    pub(crate) fn mode_low(&self) -> u8 {
        self.regs[0x29]
    }

    /// CRTC R21の同時アクセス／マスク設定を通してテキストVRAMへ書く。
    pub(crate) fn write_tvram(&self, offset: u32, value: u8, tvram: &mut [u8]) {
        let offset = (offset as usize) & 0x7_ffff;
        let masked = self.regs[0x2a] & 2 != 0;
        let mut write = |address: usize| {
            let Some(byte) = tvram.get_mut(address) else {
                return;
            };
            *byte = if masked {
                let mask = self.regs[0x2e + (address & 1)];
                (*byte & mask) | (value & !mask)
            } else {
                value
            };
        };
        if self.regs[0x2a] & 1 != 0 {
            let offset = offset & 0x1_ffff;
            for plane in 0..4 {
                if self.regs[0x2b] & (0x10 << plane) != 0 {
                    write(offset + plane * 0x20_000);
                }
            }
        } else {
            write(offset);
        }
    }

    /// 現在のレジスタ値または入力から `v_total` に対応する描画・転送情報を算出して返す。
    pub(crate) fn v_total(&self) -> u16 {
        self.v_total
    }

    /// `high_resolution` の条件が現在成立しているかを、副作用なく判定して返す。
    pub(crate) fn high_resolution(&self) -> bool {
        self.regs[0x29] & 0x10 != 0
    }

    /// 現在のレジスタ値または入力から `fast_clear_dimensions` に対応する描画・転送情報を算出して返す。
    pub(crate) fn fast_clear_dimensions(&self) -> (u32, u32) {
        (
            if self.regs[0x29] & 3 != 0 { 512 } else { 256 },
            if self.regs[0x29] & 4 != 0 { 512 } else { 256 },
        )
    }

    /// MFPへ入力する現在のGPIP信号レベルを各デバイスから合成する。
    pub(crate) fn gpip(&self, horizontal_sync_high: bool) -> u8 {
        let visible = (self.v_start..self.v_end).contains(&self.current_line);
        // GPIP3 (OPM IRQ) はactive-low。CRTC単体では非assertのhighを返し、
        // BusがYM2151のIRQ状態に応じてこのbitを落とす。
        let mut value = 0x28 | if visible { 0x13 } else { 0x03 };
        if self.current_line != self.raster_line {
            value |= 0x40;
        }
        value | if horizontal_sync_high { 0x80 } else { 0 }
    }

    /// 入力値を `pair` に対応する内部表現へ変換して返す。
    fn pair(&self, register: usize) -> u16 {
        (u16::from(self.regs[register]) << 8) | u16::from(self.regs[register + 1])
    }

    /// CRTCレジスタから解像度・同期・走査タイミングを再計算する。
    fn recalculate(&mut self, register: usize) {
        match register {
            0x04 | 0x05 => self.h_start = self.pair(0x04) & 1023,
            0x06 | 0x07 => self.h_end = self.pair(0x06) & 1023,
            0x08 | 0x09 => self.v_total = (self.pair(0x08) & 1023).max(1),
            0x0c | 0x0d => self.v_start = self.pair(0x0c) & 1023,
            0x0e | 0x0f => self.v_end = self.pair(0x0e) & 1023,
            0x12 | 0x13 => self.raster_line = self.pair(0x12) & 1023,
            0x14 | 0x15 => self.text_scroll[0] = self.pair(0x14) & 1023,
            0x16 | 0x17 => self.text_scroll[1] = self.pair(0x16) & 1023,
            0x18..=0x27 => {
                let pair = (register - 0x18) / 2;
                let plane = pair / 2;
                let axis = pair & 1;
                let base = 0x18 + pair * 2;
                self.graphic_scroll[plane][axis] =
                    self.pair(base) & if plane == 0 { 1023 } else { 511 };
            }
            _ => {}
        }
        self.width = self
            .h_end
            .saturating_sub(self.h_start)
            .saturating_mul(8)
            .clamp(1, 1024);
        let raw_height = self.v_end.saturating_sub(self.v_start).max(1);
        self.height = match self.regs[0x29] & 0x14 {
            0x10 => raw_height / 2,
            0x04 => raw_height.saturating_mul(2),
            _ => raw_height,
        }
        .clamp(1, 1024);
    }

    /// CRTCラスタコピー指定に従いテキストVRAMの対象行を複製する。
    fn raster_copy(&mut self, tvram: &mut [u8]) {
        let source = usize::from(self.regs[0x2c]) << 9;
        let destination = usize::from(self.regs[0x2d]) << 9;
        const LINE_BYTES: usize = 512;
        let mut line = [0u8; LINE_BYTES];
        for plane in 0..4 {
            if self.regs[0x2b] & (1 << plane) == 0 {
                continue;
            }
            let plane_offset = plane * 0x20_000;
            let source = source + plane_offset;
            let destination = destination + plane_offset;
            if source + LINE_BYTES <= tvram.len() && destination + LINE_BYTES <= tvram.len() {
                line.copy_from_slice(&tvram[source..source + LINE_BYTES]);
                tvram[destination..destination + LINE_BYTES].copy_from_slice(&line);
            }
        }
        self.raster_copy_armed = [false; 2];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// `register_pairs_update_visible_size_and_scroll` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn register_pairs_update_visible_size_and_scroll() {
        let mut crtc = Crtc::default();
        let mut tvram = vec![0; 0x80000];
        crtc.write(0x04, 0, &mut tvram);
        crtc.write(0x05, 10, &mut tvram);
        crtc.write(0x06, 0, &mut tvram);
        crtc.write(0x07, 90, &mut tvram);
        crtc.write(0x14, 1, &mut tvram);
        crtc.write(0x15, 2, &mut tvram);
        assert_eq!(crtc.dimensions().0, 640);
        assert_eq!(crtc.text_scroll().0, 258);
    }

    #[test]
    /// `concurrent_masked_tvram_write_updates_selected_planes` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn concurrent_masked_tvram_write_updates_selected_planes() {
        let mut crtc = Crtc::default();
        let mut tvram = vec![0xa5; 0x80000];
        crtc.regs[0x2a] = 3;
        crtc.regs[0x2b] = 0x50; // planes 0 and 2
        crtc.regs[0x2e] = 0xf0;
        crtc.regs[0x2f] = 0x0f;
        crtc.write_tvram(1, 0x3c, &mut tvram);
        assert_eq!(tvram[1], 0x3c & 0xf0 | 0xa5 & 0x0f);
        assert_eq!(tvram[0x20001], 0xa5);
        assert_eq!(tvram[0x40001], 0x3c & 0xf0 | 0xa5 & 0x0f);
    }

    #[test]
    /// `operation_port_returns_fast_clear_plane_mask` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn operation_port_returns_fast_clear_plane_mask() {
        let mut crtc = Crtc::default();
        let mut tvram = vec![0; 0x80000];
        crtc.write(0x2b, 0x05, &mut tvram);
        assert_eq!(crtc.write(0x481, 2, &mut tvram), Some(0xf0f0));
        assert_eq!(crtc.read(0x481) & 2, 0);
    }

    #[test]
    /// `high_resolution_256_line_mode_samples_odd_raw_scanlines` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn high_resolution_256_line_mode_samples_odd_raw_scanlines() {
        let mut crtc = Crtc::default();
        crtc.regs[0x29] = 0x10;
        crtc.current_line = crtc.v_start;
        assert_eq!(crtc.visible_output_lines(), [None, None]);
        crtc.current_line += 1;
        assert_eq!(crtc.visible_output_lines(), [Some(0), None]);
    }
}
