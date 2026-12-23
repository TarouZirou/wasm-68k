//! クリーンルーム実装のX68000互換8KiB SCSIブートROM（GPL-2.0-only）。
//!
//! Sharp実機の `SCSIEXROM.DAT` / `SCSIINROM.DAT` を一切含まず、機種に応じた
//! 識別ヘッダ（`SCSIEX` / `$EA0020` または `SCSIIN` / `$FC0020`）と最小の
//! 68000ブート・IOCS初期化スタブを提供する。

use crate::MachineModel;

/// 8KiB拡張・内蔵SCSI ROMサイズ。
pub const SCSI_ROM_BYTES: usize = 0x2000;

/// 指定機種に適合するクリーンルーム互換8KiB SCSI ROMを生成する。
///
/// - X68000 / X68000 XVI: `$EA0000` 拡張ボード向け (`SCSIEX`, vector `$00EA0020`)
/// - X68030: `$FC0000` 内蔵SCSI向け (`SCSIIN`, vector `$00FC0020`)
pub fn builtin_scsi_rom(model: MachineModel) -> Vec<u8> {
    let mut rom = vec![0xffu8; SCSI_ROM_BYTES];
    let (base, signature): (u32, &[u8; 6]) = match model {
        MachineModel::X68000 | MachineModel::X68000Xvi => (0x00ea_0000, b"SCSIEX"),
        MachineModel::X68030 => (0x00fc_0000, b"SCSIIN"),
    };

    // +0x0000: リセット／初期化ベクタ（Machine::load_romの機種整合チェックにも適合）
    let entry = base + 0x0020;
    rom[0..4].copy_from_slice(&entry.to_be_bytes());
    // +0x0004..0x001F: 未使用ベクタ領域を0クリア
    rom[4..0x20].fill(0);

    // +0x0020: BRA.W +0x0040 (entry + 2 + 0x001E = base + 0x0040)
    rom[0x20..0x24].copy_from_slice(&[0x60, 0x00, 0x00, 0x1e]);
    // +0x0024: 6バイト識別シグネチャ ("SCSIEX" or "SCSIIN") + 終端
    rom[0x24..0x2a].copy_from_slice(signature);
    rom[0x2a..0x40].fill(0);

    // +0x0040: クリーンルーム68000初期化ルーチン
    //   1) IOCS $F5 (_SCSIDRV) ベクタ ($000007D4 = 0x400 + 0xF5 * 4) に安全なエラー返却ハンドラを登録
    //   2) 呼び出し元IPLへ RTS で正常復帰する（FDD/他媒体ブートを阻害しない）
    let iocs_handler = base + 0x0060;
    let mut code: Vec<u8> = Vec::new();
    // move.l #iocs_handler, ($07d4).w
    code.extend_from_slice(&[0x21, 0xfc]);
    code.extend_from_slice(&iocs_handler.to_be_bytes());
    code.extend_from_slice(&0x07d4u16.to_be_bytes());
    // moveq #0, d0
    code.extend_from_slice(&[0x70, 0x00]);
    // rts
    code.extend_from_slice(&[0x4e, 0x75]);
    rom[0x40..0x40 + code.len()].copy_from_slice(&code);

    // +0x0060: 最小 _SCSIDRV IOCS ハンドラ（未対応ファンクションは -1 を返して RTS）
    //   moveq #-1, d0 (0x70ff) / rts (0x4e75)
    rom[0x60..0x64].copy_from_slice(&[0x70, 0xff, 0x4e, 0x75]);

    rom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_profile_matched_scsi_roms() {
        let ex = builtin_scsi_rom(MachineModel::X68000);
        assert_eq!(ex.len(), SCSI_ROM_BYTES);
        assert_eq!(&ex[0..4], &0x00ea_0020u32.to_be_bytes());
        assert_eq!(&ex[0x24..0x2a], b"SCSIEX");

        let internal = builtin_scsi_rom(MachineModel::X68030);
        assert_eq!(internal.len(), SCSI_ROM_BYTES);
        assert_eq!(&internal[0..4], &0x00fc_0020u32.to_be_bytes());
        assert_eq!(&internal[0x24..0x2a], b"SCSIIN");
    }
}
