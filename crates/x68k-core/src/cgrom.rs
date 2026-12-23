//! パブリックドメイン東雲フォント由来のX68000互換768KiB CGROM（$F00000–$FBFFFF）。
//!
//! ユーザーが実機 `CGROM.DAT` を読み込んでいない場合のフォールバックとして使用する。
//! 下位16×16 JIS非漢字・第1水準・第2水準および8×8/8×16 ANKをLZ4圧縮で内蔵し、
//! 初回アクセス時にプロセス共通の768KiBイメージ（12×12 / 12×24 / 24×24 を含む）へ
//! 一度だけ展開する。

use std::sync::OnceLock;

/// X68000標準CGROMサイズ (768 KiB)。
pub const CGROM_BYTES: usize = 0x0c_0000;

const LOWER_BYTES: usize = 0x3b800;
const GLYPH_COUNT_16: usize = 752 + 3008 + 3478; // 非漢字 + JIS第1水準 + JIS第2水準
const OFFSET_ANK_8X16: usize = 0x3a800;
const OFFSET_ANK_12X12: usize = 0x3b800;
const OFFSET_ANK_12X24: usize = 0x3d000;
const OFFSET_KANJI_24X24: usize = 0x40000;

static SHINONOME_LOWER_LZ4: &[u8] = include_bytes!("../assets/cgrom_shinonome_16.lz4");
static BUILTIN_CGROM: OnceLock<Vec<u8>> = OnceLock::new();

/// プロセス全体で共有する768KiB互換CGROMイメージを返す。
pub fn builtin_cgrom() -> &'static [u8] {
    BUILTIN_CGROM.get_or_init(build_full_cgrom).as_slice()
}

/// 圧縮済み東雲16pxフォントを展開し、12×12 / 12×24 / 24×24 領域まで含めた
/// 完全な768KiB X68000 CGROMレイアウトを構築する。
fn build_full_cgrom() -> Vec<u8> {
    let lower = lz4_flex::decompress_size_prepended(SHINONOME_LOWER_LZ4)
        .expect("embedded Shinonome CGROM LZ4 payload is valid");
    debug_assert_eq!(lower.len(), LOWER_BYTES);

    let mut rom = vec![0u8; CGROM_BYTES];
    rom[..lower.len()].copy_from_slice(&lower);

    // 12×12 ANK ($F3B800, 24 bytes/char) および 12×24 ANK ($F3D000, 48 bytes/char) を
    // 8×16 ANK ($F3A800) から最近傍1.5倍スケールで生成する。
    for code in 0..256usize {
        let src_off = OFFSET_ANK_8X16 + code * 16;
        let dst12_off = OFFSET_ANK_12X12 + code * 24;
        let dst24_off = OFFSET_ANK_12X24 + code * 48;
        for y in 0..12usize {
            let sy = (y * 16) / 12;
            let row = rom[src_off + sy];
            let mut out = 0u16;
            for x in 0..12usize {
                let sx = (x * 8) / 12;
                if (row & (0x80 >> sx)) != 0 {
                    out |= 0x8000 >> x;
                }
            }
            let [hi, lo] = out.to_be_bytes();
            rom[dst12_off + y * 2] = hi;
            rom[dst12_off + y * 2 + 1] = lo;
        }
        for y in 0..24usize {
            let sy = (y * 16) / 24;
            let row = rom[src_off + sy];
            let mut out = 0u16;
            for x in 0..12usize {
                let sx = (x * 8) / 12;
                if (row & (0x80 >> sx)) != 0 {
                    out |= 0x8000 >> x;
                }
            }
            let [hi, lo] = out.to_be_bytes();
            rom[dst24_off + y * 2] = hi;
            rom[dst24_off + y * 2 + 1] = lo;
        }
    }

    // 24×24 全角フォント ($F40000, 72 bytes/char) を 16×16 ($F00000, 32 bytes/char) から
    // 1.5倍スケールで生成する。
    for slot in 0..GLYPH_COUNT_16 {
        let src_off = slot * 32;
        let dst_off = OFFSET_KANJI_24X24 + slot * 72;
        for y in 0..24usize {
            let sy = (y * 16) / 24;
            let src_word = u16::from_be_bytes([rom[src_off + sy * 2], rom[src_off + sy * 2 + 1]]);
            if src_word == 0 {
                continue;
            }
            let mut out = 0u32;
            for x in 0..24usize {
                let sx = (x * 16) / 24;
                if (src_word & (0x8000 >> sx)) != 0 {
                    out |= 1u32 << (23 - x);
                }
            }
            rom[dst_off + y * 3] = ((out >> 16) & 0xff) as u8;
            rom[dst_off + y * 3 + 1] = ((out >> 8) & 0xff) as u8;
            rom[dst_off + y * 3 + 2] = (out & 0xff) as u8;
        }
    }

    rom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_cgrom_has_full_768k_layout_with_ank_and_jis_glyphs() {
        let rom = builtin_cgrom();
        assert_eq!(rom.len(), CGROM_BYTES);

        // 8x16 ANK 'A' (0x41) と半角カナ 'ｱ' (0xB1)
        let glyph_a = &rom[OFFSET_ANK_8X16 + 0x41 * 16..OFFSET_ANK_8X16 + 0x42 * 16];
        assert!(glyph_a.iter().any(|&b| b != 0));
        let glyph_kana = &rom[OFFSET_ANK_8X16 + 0xb1 * 16..OFFSET_ANK_8X16 + 0xb2 * 16];
        assert!(glyph_kana.iter().any(|&b| b != 0));

        // 16x16 ひらがな 'あ' (JIS 0x2422) と漢字 '漢' (JIS 0x3441)
        let slot_a = (0x24 - 0x21) * 94 + (0x22 - 0x21);
        assert!(rom[slot_a * 32..(slot_a + 1) * 32].iter().any(|&b| b != 0));
        let slot_kan = (0x34 - 0x30 + 8) * 94 + (0x41 - 0x21);
        assert!(
            rom[slot_kan * 32..(slot_kan + 1) * 32]
                .iter()
                .any(|&b| b != 0)
        );

        // 24x24 スケール済み漢字 '漢'
        let off_24 = OFFSET_KANJI_24X24 + slot_kan * 72;
        assert!(rom[off_24..off_24 + 72].iter().any(|&b| b != 0));
    }
}
