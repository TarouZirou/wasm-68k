//! セントロニクス・プリンタポート（$E8C001: DATA / $E8C003: STROBE）。
//!
//! STROBEの立下りエッジ（1 → 0）でDATAレジスタの1バイトを印字バッファへ取り込む。
//! Human68k の `PRN:` 出力やESC/Pデータをホスト側へ書き出すために利用する。

use serde::{Deserialize, Serialize};

const MAX_PRINTER_BUFFER: usize = 256 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PrinterPort {
    data: u8,
    strobe: u8,
    #[serde(skip, default)]
    buffer: Vec<u8>,
}

impl Default for PrinterPort {
    /// ハードウェアのリセット直後に相当する既定状態を構築して返す。
    fn default() -> Self {
        Self {
            data: 0,
            strobe: 1,
            buffer: Vec::new(),
        }
    }
}

impl PrinterPort {
    /// プリンタデータレジスタ (`$E8C001`) へ書き込む。
    pub(crate) fn write_data(&mut self, value: u8) {
        self.data = value;
    }

    /// プリンタストローブ (`$E8C003`) へ書き込み、立下りエッジで1バイトを取り込む。
    pub(crate) fn write_strobe(&mut self, value: u8) {
        let next = value & 1;
        if self.strobe == 1 && next == 0 {
            if self.buffer.len() >= MAX_PRINTER_BUFFER {
                self.buffer.drain(..MAX_PRINTER_BUFFER / 2);
            }
            self.buffer.push(self.data);
        }
        self.strobe = next;
    }

    /// 蓄積済みの印字データを取り出す。
    pub(crate) fn drain(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.buffer)
    }

    /// 未回収の印字バイト数を返す。
    pub(crate) fn buffered_len(&self) -> usize {
        self.buffer.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_bytes_on_strobe_falling_edge() {
        let mut prn = PrinterPort::default();
        for &b in b"X68000\r\n" {
            prn.write_data(b);
            prn.write_strobe(0);
            prn.write_strobe(1);
        }
        assert_eq!(prn.buffered_len(), 8);
        assert_eq!(prn.drain(), b"X68000\r\n");
        assert_eq!(prn.buffered_len(), 0);
    }
}
