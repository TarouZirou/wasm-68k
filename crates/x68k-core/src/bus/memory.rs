//! X68000物理メモリマップ、I/Oデコード、ウェイト計算および `AddressBus` 実装。

use m68k::AddressBus;
use m68k::core::memory::{BusFault, BusFaultKind};

use crate::MachineModel;

use super::{
    ADPCM_BASE, AREA_BASE, Bus, CGROM_BASE, CGROM_SIZE, CRTC_BASE, DMA_BASE, FDC_BASE, GVRAM_BASE,
    HDC_BASE, IOC_BASE, MFP_BASE, MIDI_BASE, NEPTUNE_BASE, NEPTUNE_END, PPI_BASE, PRINTER_DATA,
    PRINTER_STROBE, RTC_BASE, SCC_BASE, SPRITE_BASE, SRAM_BASE, SRAM_SIZE, SYSTEM_BASE, TVRAM_BASE,
    TVRAM_SIZE, VIDEO_BASE, YM_BASE,
};

impl Bus {
    /// 対象のメモリまたはレジスタを読み取り、現在値を呼び出し側へ返す。
    pub(super) fn read_mapped(&mut self, address: u32) -> Option<u8> {
        let address = self.mask_address(address);
        self.record_memory_wait(address);
        if !self.supervisor && address < self.supervisor_limit {
            return None;
        }
        if self.reset_overlay && address < 8 && !self.ipl.is_empty() {
            let vector_base = self.ipl.len().saturating_sub(0x1_0000);
            return self.ipl.get(vector_base + address as usize).copied();
        }
        if let Some(value) = get_range(&self.ram, 0, address) {
            return Some(value);
        }
        if (GVRAM_BASE..GVRAM_BASE + 0x20_0000).contains(&address) {
            return Some(
                self.gvram
                    .read(address - GVRAM_BASE, self.devices.crtc.memory_mode()),
            );
        }
        if let Some(value) = get_range(&self.tvram, TVRAM_BASE, address) {
            return Some(value);
        }
        if (SPRITE_BASE..SPRITE_BASE + 0x1_0000).contains(&address) {
            return Some(self.sprite_ram.read(address - SPRITE_BASE));
        }
        // SRAM $ED0008.w はIPL/Human68kが参照する搭載RAM容量（64KiB単位）。
        // 実SRAM dumpの初期値に依存させると0xffffを巨大なRAMとして解釈し、
        // 実在しない領域へメモリ管理情報を書いて実行不能になる。
        if address == SRAM_BASE + 8 {
            return Some(((self.ram.len() >> 16) as u16).to_be_bytes()[0]);
        }
        if address == SRAM_BASE + 9 {
            return Some(((self.ram.len() >> 16) as u16).to_be_bytes()[1]);
        }
        if let Some(value) = get_range(&self.sram, SRAM_BASE, address) {
            return Some(value);
        }
        if (CGROM_BASE..CGROM_BASE + CGROM_SIZE).contains(&address) {
            // ユーザー所有のCGROM.DATが未読込の間は、内蔵のパブリックドメイン
            // 互換CGROM（東雲フォント768KiB）をフォールバックとして公開する。
            let cgrom = if self.cgrom.is_empty() {
                crate::cgrom::builtin_cgrom()
            } else {
                self.cgrom.as_slice()
            };
            return Some(cgrom.get((address - CGROM_BASE) as usize).copied().unwrap_or(0));
        }
        let scsi_base = self.scsi_rom_base();
        if (self.scsi_rom.is_empty() || scsi_base != 0x00fc_0000)
            && (0x00fc_0000..0x00fe_0000).contains(&address)
        {
            // 内蔵SCSI未搭載機でもIPL/Human68kと一部ゲームは$FC0000窓を存在確認する。
            return Some(0xff);
        }
        if let Some(value) = get_range(&self.scsi_rom, scsi_base, address) {
            return Some(value);
        }
        // IPLはアドレス空間の末尾へ配置する（128KiBならFE0000、256KiBならFC0000）。
        let ipl_base = 0x0100_0000u32.saturating_sub(self.ipl.len() as u32);
        if let Some(value) = get_range(&self.ipl, ipl_base, address) {
            return Some(value);
        }
        if self.model == MachineModel::X68030 && address >= 0x0100_0000 {
            // 030 IPL/Human68kの拡張RAM走査用open bus応答。
            return Some(0xff);
        }
        self.read_io(address)
    }

    /// マップ済み領域へ1バイト書き込み、バス応答があれば `true` を返す。
    pub(super) fn write_mapped(&mut self, address: u32, value: u8) -> bool {
        let address = self.mask_address(address);
        self.record_memory_wait(address);
        if !self.supervisor && address < self.supervisor_limit {
            return false;
        }
        if set_range(&mut self.ram, 0, address, value) {
            return true;
        }
        if (TVRAM_BASE..TVRAM_BASE + TVRAM_SIZE as u32).contains(&address) {
            self.devices
                .crtc
                .write_tvram(address - TVRAM_BASE, value, &mut self.tvram);
            self.mark_video_dirty();
            return true;
        }
        if (SPRITE_BASE..SPRITE_BASE + 0x1_0000).contains(&address) {
            self.sprite_ram.write(address - SPRITE_BASE, value);
            self.mark_video_dirty();
            return true;
        }
        if (GVRAM_BASE..GVRAM_BASE + 0x20_0000).contains(&address) {
            self.gvram
                .write(address - GVRAM_BASE, value, self.devices.crtc.memory_mode());
            self.mark_video_dirty();
            return true;
        }
        if address >= SRAM_BASE && address < SRAM_BASE + SRAM_SIZE as u32 {
            if self.sram_write_enabled {
                let idx = (address - SRAM_BASE) as usize;
                if self.sram[idx] != value {
                    self.sram[idx] = value;
                    self.sram_revision = self.sram_revision.wrapping_add(1);
                }
            }
            return true;
        }
        let scsi_base = self.scsi_rom_base();
        let ipl_base = 0x0100_0000u32.saturating_sub(self.ipl.len() as u32);
        if (CGROM_BASE..CGROM_BASE + CGROM_SIZE).contains(&address)
            || (!self.scsi_rom.is_empty()
                && (scsi_base..scsi_base + self.scsi_rom.len() as u32).contains(&address))
            || (0x00fc_0000..0x00fe_0000).contains(&address)
            || (!self.ipl.is_empty()
                && (ipl_base..ipl_base + self.ipl.len() as u32).contains(&address))
        {
            // ROMは書換わらないがバスcycle自体には応答する。
            return true;
        }
        if self.model == MachineModel::X68030 && address >= 0x0100_0000 {
            return true;
        }
        self.write_io(address, value)
    }

    /// CPU型に応じて24bitまたは32bitの物理アドレスへマスクする。
    pub(super) fn mask_address(&self, address: u32) -> u32 {
        match self.model {
            // M68EC030のレジスタ／拡張空間は32-bitのまま保持する一方、
            // 68000互換コードが符号拡張した0xFFxx_xxxxはオンボードの
            // 24-bit legacy windowへdecodeされる。
            MachineModel::X68030 if address >= 0xff00_0000 => address & 0x00ff_ffff,
            MachineModel::X68030 => address,
            _ => address & 0x00ff_ffff,
        }
    }

    /// 発生したバス例外のアドレス・方向・サイズを診断状態へ記録する。
    fn record_bus_fault(&mut self, address: u32) -> BusFault {
        let address = self.mask_address(address);
        self.first_fault_address.get_or_insert(address);
        self.last_fault_address = Some(address);
        self.fault_count = self.fault_count.wrapping_add(1);
        BusFault {
            kind: BusFaultKind::BusError,
            address,
        }
    }

    #[inline(always)]
    /// アドレスが高速直接RAM経路を安全に利用できる場合の添字を返す。
    fn direct_ram_index(&self, address: u32, size: usize, read: bool) -> Option<usize> {
        let address = self.mask_address(address);
        if !self.supervisor && address < self.supervisor_limit {
            return None;
        }
        if read && self.reset_overlay && address < 8 && !self.ipl.is_empty() {
            return None;
        }
        let start = usize::try_from(address).ok()?;
        start
            .checked_add(size)
            .filter(|&end| end <= self.ram.len())
            .map(|_| start)
    }

    #[inline(always)]
    /// アドレスがIPL ROMへの高速直接読出し経路を利用できる場合の添字を返す。
    fn direct_ipl_index(&self, address: u32, size: usize) -> Option<usize> {
        let ipl_len = self.ipl.len();
        if ipl_len == 0 {
            return None;
        }
        let address = self.mask_address(address);
        let ipl_base = 0x0100_0000u32.saturating_sub(ipl_len as u32);
        let offset = address.checked_sub(ipl_base)? as usize;
        offset
            .checked_add(size)
            .filter(|&end| end <= ipl_len)
            .map(|_| offset)
    }

    #[inline(always)]
    /// 直接RAMアクセスで省略したバスウェイトをまとめてCPUへ反映する。
    fn record_ram_waits(&mut self, size: usize) {
        if self.model == MachineModel::X68030 && self.devices.system.has_memory_wait() {
            self.accumulated_wait = self
                .accumulated_wait
                .saturating_add(self.devices.system.memory_wait(false) * size as u32);
        }
    }

    #[inline(always)]
    /// 直接ROMアクセスで省略したバスウェイトをまとめてCPUへ反映する。
    fn record_rom_waits(&mut self, size: usize) {
        if self.model == MachineModel::X68030 && self.devices.system.has_memory_wait() {
            self.accumulated_wait = self
                .accumulated_wait
                .saturating_add(self.devices.system.memory_wait(true) * size as u32);
        }
    }

    /// 機種別メモリマップからSCSI ROMのベースアドレスを返す。
    fn scsi_rom_base(&self) -> u32 {
        if self.scsi_rom.len() == 0x20_000 || self.model == MachineModel::X68030 {
            0x00fc_0000
        } else {
            0x00ea_0000
        }
    }

    /// メモリアクセスのウェイトクロックをCPU実行時間へ加算する。
    #[inline]
    fn record_memory_wait(&mut self, address: u32) {
        if self.model != MachineModel::X68030 || !self.devices.system.has_memory_wait() {
            return;
        }
        let reset_rom = self.reset_overlay && address < 8 && !self.ipl.is_empty();
        let ipl_base = 0x0100_0000u32.saturating_sub(self.ipl.len() as u32);
        let rom = reset_rom
            || (!self.ipl.is_empty()
                && (ipl_base..ipl_base.saturating_add(self.ipl.len() as u32)).contains(&address))
            || (!self.cgrom.is_empty()
                && (CGROM_BASE..CGROM_BASE + self.cgrom.len() as u32).contains(&address))
            || (!self.scsi_rom.is_empty()
                && (self.scsi_rom_base()
                    ..self
                        .scsi_rom_base()
                        .saturating_add(self.scsi_rom.len() as u32))
                    .contains(&address));
        if rom {
            self.accumulated_wait = self
                .accumulated_wait
                .saturating_add(self.devices.system.memory_wait(true));
        } else if (address as usize) < self.ram.len() {
            self.accumulated_wait = self
                .accumulated_wait
                .saturating_add(self.devices.system.memory_wait(false));
        }
    }

    /// I/O空間の1バイト読み込みを対応デバイスへ振り分ける。
    pub(super) fn read_io(&mut self, address: u32) -> Option<u8> {
        self.irq_dirty = true;
        if let Some((offset, spc)) = self.hdc_register_offset(address) {
            return Some(if spc {
                self.devices.hdc.read_spc(offset, &self.media)
            } else {
                self.devices.hdc.read(offset, &self.media)
            });
        }
        if self.is_disconnected_legacy_hdc(address) {
            return Some(0xff);
        }
        match address {
            CRTC_BASE..=0xe8_1fff => Some(self.devices.crtc.read(address - CRTC_BASE)),
            VIDEO_BASE..=0xe8_3fff => Some(self.devices.video.read(address - VIDEO_BASE)),
            DMA_BASE..=0xe8_5fff => Some(self.devices.dma.read(address - DMA_BASE)),
            AREA_BASE..=0xe8_7fff => Some(0xff),
            MFP_BASE..=0xe8_9fff => {
                let mut gpip = self
                    .devices
                    .crtc
                    .gpip(self.scheduler.horizontal_sync_high());
                if self.devices.audio.ym_irq_asserted() {
                    gpip &= !0x08;
                }
                Some(self.devices.mfp.read(address - MFP_BASE, gpip))
            }
            RTC_BASE..=0xe8_bfff => Some(self.devices.rtc.read(address - RTC_BASE)),
            SYSTEM_BASE..=0xe8_ffff => Some(self.devices.system.read(address - SYSTEM_BASE)),
            YM_BASE..=0xe9_1fff => Some(self.devices.audio.read_ym(address - YM_BASE)),
            ADPCM_BASE..=0xe9_3fff => Some(self.devices.audio.read_adpcm(address - ADPCM_BASE)),
            FDC_BASE..=0xe9_5fff => {
                let value = self.devices.fdc.read(address - FDC_BASE, &self.media);
                self.refresh_ioc_requests();
                Some(value)
            }
            HDC_BASE..=0xe9_7fff => None,
            SCC_BASE..=0xe9_9fff => Some(self.devices.scc.read(address - SCC_BASE)),
            PPI_BASE..=0xe9_bfff => Some(self.devices.ppi.read(address - PPI_BASE)),
            IOC_BASE..=0xe9_dfff => Some(if address - IOC_BASE == 1 {
                self.refresh_ioc_requests();
                self.ioc_status()
            } else {
                0xff
            }),
            MIDI_BASE..=0xea_faff => Some(self.devices.midi.read(address - MIDI_BASE)),
            NEPTUNE_BASE..=NEPTUNE_END => self.devices.neptune.read(address - NEPTUNE_BASE),
            0xea_0000..=0xea_ffff if self.model == MachineModel::X68030 => Some(0xff),
            _ => None,
        }
    }

    /// I/O空間の1バイト書き込みを対応デバイスへ振り分ける。
    pub(super) fn write_io(&mut self, address: u32, value: u8) -> bool {
        self.irq_dirty = true;
        if (YM_BASE..=YM_BASE + 0x1fff).contains(&address) {
            let irq_was_asserted = self.devices.audio.ym_irq_asserted();
            self.devices.audio.write_ym(address - YM_BASE, value);
            if irq_was_asserted
                && !self.devices.audio.ym_irq_asserted()
                && self.devices.mfp.gpip_rising_edge(0x08)
            {
                self.devices.mfp.raise(12);
            }
            return true;
        }
        if (ADPCM_BASE..=ADPCM_BASE + 0x1fff).contains(&address) {
            self.devices.audio.write_adpcm(address - ADPCM_BASE, value);
            return true;
        }
        if (MIDI_BASE..=MIDI_BASE + 0xff).contains(&address) {
            self.devices.midi.write(address - MIDI_BASE, value);
            return true;
        }
        if (NEPTUNE_BASE..=NEPTUNE_END).contains(&address) {
            return self.devices.neptune.write(address - NEPTUNE_BASE, value);
        }
        if let Some((offset, spc)) = self.hdc_register_offset(address) {
            if spc {
                self.devices.hdc.write_spc(offset, value, &mut self.media);
            } else {
                self.devices.hdc.write(offset, value, &mut self.media);
            }
            return true;
        }
        if self.is_disconnected_legacy_hdc(address) {
            return true;
        }
        match address {
            CRTC_BASE..=0xe8_1fff => {
                let fast_clear =
                    self.devices
                        .crtc
                        .write(address - CRTC_BASE, value, &mut self.tvram);
                if let Some(mask) = fast_clear {
                    let scroll = self.devices.crtc.graphic_scrolls()[0];
                    let (width, height) = self.devices.crtc.fast_clear_dimensions();
                    self.gvram.fast_clear(mask, scroll, width, height);
                }
                self.scheduler.set_video_timing(
                    self.devices.crtc.v_total(),
                    self.devices.crtc.high_resolution(),
                );
                self.mark_video_dirty();
                true
            }
            VIDEO_BASE..=0xe8_3fff => {
                self.devices.video.write(address - VIDEO_BASE, value);
                self.mark_video_dirty();
                true
            }
            DMA_BASE..=0xe8_5fff => {
                self.devices.dma.write(address - DMA_BASE, value);
                if address & 0x3f == 7 && value & 0x80 != 0 {
                    let channel = ((address - DMA_BASE) >> 6 & 3) as usize;
                    self.service_dma_chain(channel);
                }
                true
            }
            AREA_BASE..=0xe8_7fff => {
                // $000000から((value + 1) * 8KiB - 1)までをsupervisor領域にする。
                self.supervisor_limit = (u32::from(value) + 1) * 0x2000;
                true
            }
            MFP_BASE..=0xe8_9fff => {
                self.devices.mfp.write(address - MFP_BASE, value);
                true
            }
            RTC_BASE..=0xe8_bfff => {
                self.devices.rtc.write(address - RTC_BASE, value);
                true
            }
            PRINTER_DATA => {
                self.devices.printer.write_data(value);
                true
            }
            PRINTER_STROBE => {
                self.devices.printer.write_strobe(value);
                true
            }
            SYSTEM_BASE..=0xe8_ffff => {
                let offset = address - SYSTEM_BASE;
                if let Some(enabled) = self.devices.system.write(offset, value) {
                    self.sram_write_enabled = enabled;
                }
                if offset & 0x0f == 1 {
                    self.mark_video_dirty();
                }
                true
            }
            FDC_BASE..=0xe9_5fff => {
                self.devices
                    .fdc
                    .write(address - FDC_BASE, value, &mut self.media);
                self.refresh_ioc_requests();
                true
            }
            HDC_BASE..=0xe9_7fff => false,
            SCC_BASE..=0xe9_9fff => {
                self.devices.scc.write(address - SCC_BASE, value);
                true
            }
            PPI_BASE..=0xe9_bfff => {
                self.devices.ppi.write(address - PPI_BASE, value);
                self.devices.audio.set_pan(self.devices.ppi.port_c());
                true
            }
            IOC_BASE..=0xe9_dfff => {
                match address - IOC_BASE {
                    1 => {
                        self.refresh_ioc_requests();
                        let previous = self.devices.ioc[1] & 0x0f;
                        let enabled = value & 0x0f;
                        self.devices.ioc[1] = enabled;
                        self.devices.ioc_request &= enabled;
                        let newly_enabled = enabled & !previous;
                        self.devices.ioc_request |=
                            Self::requests_for_signal(self.devices.ioc_signal, newly_enabled);
                    }
                    3 => self.devices.ioc[3] = value & 0xfc,
                    _ => {}
                }
                true
            }
            0xea_0000..=0xea_ffff if self.model == MachineModel::X68030 => true,
            _ => false,
        }
    }

    /// CPUアドレスをSASIまたはSCSIコントローラのレジスタ番号へ変換する。
    fn hdc_register_offset(&self, address: u32) -> Option<(u32, bool)> {
        let raw = address.checked_sub(HDC_BASE)?;
        match self.model {
            MachineModel::X68000 if raw <= 0x1f => Some((raw, false)),
            MachineModel::X68000
                if self.scsi_rom.len() == 0x2000 && (0x20..=0x3f).contains(&raw) =>
            {
                Some((raw - 0x20, true))
            }
            MachineModel::X68000Xvi | MachineModel::X68030 if (0x20..=0x3f).contains(&raw) => {
                Some((raw - 0x20, true))
            }
            _ => None,
        }
    }

    /// 初代SASI専用の旧レジスタ窓がXVI/030で未接続扱いになるかを判定する。
    fn is_disconnected_legacy_hdc(&self, address: u32) -> bool {
        self.model != MachineModel::X68000 && (HDC_BASE..HDC_BASE + 0x20).contains(&address)
    }
}

impl AddressBus for Bus {
    fn set_supervisor_mode(&mut self, supervisor: bool) {
        self.supervisor = supervisor;
    }

    #[inline]
    fn read_byte(&mut self, address: u32) -> u8 {
        if let Some(index) = self.direct_ram_index(address, 1, true) {
            self.record_ram_waits(1);
            return self.ram[index];
        }
        if let Some(index) = self.direct_ipl_index(address, 1) {
            self.record_rom_waits(1);
            return self.ipl[index];
        }
        self.read_mapped(address).unwrap_or(0xff)
    }

    #[inline]
    fn read_word(&mut self, address: u32) -> u16 {
        if let Some(index) = self.direct_ram_index(address, 2, true) {
            self.record_ram_waits(2);
            return u16::from_be_bytes([self.ram[index], self.ram[index + 1]]);
        }
        if let Some(index) = self.direct_ipl_index(address, 2) {
            self.record_rom_waits(2);
            return u16::from_be_bytes([self.ipl[index], self.ipl[index + 1]]);
        }
        u16::from_be_bytes([
            self.read_byte(address),
            self.read_byte(address.wrapping_add(1)),
        ])
    }

    #[inline]
    fn read_long(&mut self, address: u32) -> u32 {
        if let Some(index) = self.direct_ram_index(address, 4, true) {
            self.record_ram_waits(4);
            return u32::from_be_bytes(
                self.ram[index..index + 4]
                    .try_into()
                    .expect("four-byte direct RAM window"),
            );
        }
        if let Some(index) = self.direct_ipl_index(address, 4) {
            self.record_rom_waits(4);
            return u32::from_be_bytes(
                self.ipl[index..index + 4]
                    .try_into()
                    .expect("four-byte direct IPL window"),
            );
        }
        u32::from_be_bytes([
            self.read_byte(address),
            self.read_byte(address.wrapping_add(1)),
            self.read_byte(address.wrapping_add(2)),
            self.read_byte(address.wrapping_add(3)),
        ])
    }

    #[inline]
    fn write_byte(&mut self, address: u32, value: u8) {
        if let Some(index) = self.direct_ram_index(address, 1, false) {
            self.record_ram_waits(1);
            self.ram[index] = value;
            return;
        }
        self.write_mapped(address, value);
    }

    #[inline]
    fn write_word(&mut self, address: u32, value: u16) {
        if let Some(index) = self.direct_ram_index(address, 2, false) {
            self.record_ram_waits(2);
            self.ram[index..index + 2].copy_from_slice(&value.to_be_bytes());
            return;
        }
        let [a, b] = value.to_be_bytes();
        self.write_byte(address, a);
        self.write_byte(address.wrapping_add(1), b);
    }

    #[inline]
    fn write_long(&mut self, address: u32, value: u32) {
        if let Some(index) = self.direct_ram_index(address, 4, false) {
            self.record_ram_waits(4);
            self.ram[index..index + 4].copy_from_slice(&value.to_be_bytes());
            return;
        }
        for (offset, byte) in value.to_be_bytes().into_iter().enumerate() {
            self.write_byte(address.wrapping_add(offset as u32), byte);
        }
    }

    #[inline]
    fn try_read_byte(&mut self, address: u32) -> Result<u8, BusFault> {
        if let Some(index) = self.direct_ram_index(address, 1, true) {
            self.record_ram_waits(1);
            return Ok(self.ram[index]);
        }
        if let Some(index) = self.direct_ipl_index(address, 1) {
            self.record_rom_waits(1);
            return Ok(self.ipl[index]);
        }
        match self.read_mapped(address) {
            Some(value) => Ok(value),
            None => Err(self.record_bus_fault(address)),
        }
    }

    #[inline]
    fn try_read_word(&mut self, address: u32) -> Result<u16, BusFault> {
        if let Some(index) = self.direct_ram_index(address, 2, true) {
            self.record_ram_waits(2);
            return Ok(u16::from_be_bytes([self.ram[index], self.ram[index + 1]]));
        }
        if let Some(index) = self.direct_ipl_index(address, 2) {
            self.record_rom_waits(2);
            return Ok(u16::from_be_bytes([self.ipl[index], self.ipl[index + 1]]));
        }
        Ok(u16::from_be_bytes([
            self.try_read_byte(address)?,
            self.try_read_byte(address.wrapping_add(1))?,
        ]))
    }

    #[inline]
    fn try_read_long(&mut self, address: u32) -> Result<u32, BusFault> {
        if let Some(index) = self.direct_ram_index(address, 4, true) {
            self.record_ram_waits(4);
            return Ok(u32::from_be_bytes(
                self.ram[index..index + 4]
                    .try_into()
                    .expect("four-byte direct RAM window"),
            ));
        }
        if let Some(index) = self.direct_ipl_index(address, 4) {
            self.record_rom_waits(4);
            return Ok(u32::from_be_bytes(
                self.ipl[index..index + 4]
                    .try_into()
                    .expect("four-byte direct IPL window"),
            ));
        }
        Ok(u32::from_be_bytes([
            self.try_read_byte(address)?,
            self.try_read_byte(address.wrapping_add(1))?,
            self.try_read_byte(address.wrapping_add(2))?,
            self.try_read_byte(address.wrapping_add(3))?,
        ]))
    }

    #[inline]
    fn try_write_byte(&mut self, address: u32, value: u8) -> Result<(), BusFault> {
        if let Some(index) = self.direct_ram_index(address, 1, false) {
            self.record_ram_waits(1);
            self.ram[index] = value;
            return Ok(());
        }
        if self.write_mapped(address, value) {
            Ok(())
        } else {
            Err(self.record_bus_fault(address))
        }
    }

    #[inline]
    fn try_write_word(&mut self, address: u32, value: u16) -> Result<(), BusFault> {
        if let Some(index) = self.direct_ram_index(address, 2, false) {
            self.record_ram_waits(2);
            self.ram[index..index + 2].copy_from_slice(&value.to_be_bytes());
            return Ok(());
        }
        let [high, low] = value.to_be_bytes();
        self.try_write_byte(address, high)?;
        self.try_write_byte(address.wrapping_add(1), low)
    }

    #[inline]
    fn try_write_long(&mut self, address: u32, value: u32) -> Result<(), BusFault> {
        if let Some(index) = self.direct_ram_index(address, 4, false) {
            self.record_ram_waits(4);
            self.ram[index..index + 4].copy_from_slice(&value.to_be_bytes());
            return Ok(());
        }
        for (offset, byte) in value.to_be_bytes().into_iter().enumerate() {
            self.try_write_byte(address.wrapping_add(offset as u32), byte)?;
        }
        Ok(())
    }

    #[inline]
    fn read_immediate_word(&mut self, address: u32) -> u16 {
        self.read_word(address)
    }

    #[inline]
    fn read_immediate_long(&mut self, address: u32) -> u32 {
        self.read_long(address)
    }

    fn interrupt_acknowledge(&mut self, level: u8) -> u32 {
        self.acknowledge_irq(level)
    }

    fn reset_devices(&mut self) {
        let reset_overlay = self.reset_overlay;
        self.reset();
        self.reset_overlay = reset_overlay;
    }
}

/// 指定アドレス範囲がバッファ内なら境界検証済みのバイトを返す。
fn get_range(bytes: &[u8], base: u32, address: u32) -> Option<u8> {
    address
        .checked_sub(base)
        .and_then(|offset| bytes.get(offset as usize).copied())
}

/// 指定アドレス範囲がバッファ内なら1バイト書き込み、成功可否を返す。
fn set_range(bytes: &mut [u8], base: u32, address: u32, value: u8) -> bool {
    let Some(offset) = address.checked_sub(base) else {
        return false;
    };
    let Some(byte) = bytes.get_mut(offset as usize) else {
        return false;
    };
    *byte = value;
    true
}
