//! X68000のバス構成、デバイス集合、クロックスケジューリングおよびDMA制御。

mod irq;
mod memory;
mod scanout;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use m68k::AddressBus;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::devices::audio::AudioSystem;
use crate::devices::crtc::{
    Crtc, SIGNAL_FRAME_BOUNDARY, SIGNAL_HSYNC, SIGNAL_RASTER, SIGNAL_VDISP_END, SIGNAL_VDISP_START,
};
use crate::devices::dma::{Dma, Transfer, TransferWidth};
use crate::devices::fdc::Fdc;
use crate::devices::gvram::GraphicVram;
use crate::devices::hdc::Hdc;
use crate::devices::mfp::Mfp;
use crate::devices::midi::MidiBoard;
use crate::devices::modem::ModemEvent;
use crate::devices::neptune::NeptuneX;
use crate::devices::ppi::Ppi;
use crate::devices::printer::PrinterPort;
use crate::devices::rtc::Rtc;
use crate::devices::scc::Scc;
use crate::devices::sprite::SpriteBg;
use crate::devices::system_port::SystemPort;
use crate::devices::video::Video;
use crate::media::MediaImage;
use crate::scheduler::{Event, Scheduler};
use crate::{
    DriveId, InputEvent, JoystickKind, MAX_SCREEN_HEIGHT, MAX_SCREEN_WIDTH, MachineConfig,
    MachineModel,
};

pub(super) const GVRAM_BASE: u32 = 0xc0_0000;
pub(super) const TVRAM_BASE: u32 = 0xe0_0000;
pub(super) const CRTC_BASE: u32 = 0xe8_0000;
pub(super) const VIDEO_BASE: u32 = 0xe8_2000;
pub(super) const DMA_BASE: u32 = 0xe8_4000;
pub(super) const AREA_BASE: u32 = 0xe8_6000;
pub(super) const MFP_BASE: u32 = 0xe8_8000;
pub(super) const RTC_BASE: u32 = 0xe8_a000;
pub(super) const PRINTER_BASE: u32 = 0xe8_c000;
pub(super) const PRINTER_DATA: u32 = PRINTER_BASE + 1;
pub(super) const PRINTER_STROBE: u32 = PRINTER_BASE + 3;
pub(super) const SYSTEM_BASE: u32 = 0xe8_e000;
pub(super) const YM_BASE: u32 = 0xe9_0000;
pub(super) const ADPCM_BASE: u32 = 0xe9_2000;
pub(super) const FDC_BASE: u32 = 0xe9_4000;
pub(super) const HDC_BASE: u32 = 0xe9_6000;
pub(super) const SCC_BASE: u32 = 0xe9_8000;
pub(super) const PPI_BASE: u32 = 0xe9_a000;
pub(super) const IOC_BASE: u32 = 0xe9_c000;
pub(super) const MIDI_BASE: u32 = 0xea_fa00;
pub(super) const SPRITE_BASE: u32 = 0xeb_0000;
pub(super) const NEPTUNE_BASE: u32 = 0xec_e000;
pub(super) const NEPTUNE_END: u32 = 0xec_e3ff;
pub(super) const SRAM_BASE: u32 = 0xed_0000;
const RESET_SUPERVISOR_LIMIT: u32 = 0x2000;
pub(super) const CGROM_BASE: u32 = 0xf0_0000;
pub(super) const CGROM_SIZE: u32 = 0x0c_0000;

pub(super) const TVRAM_SIZE: usize = 0x08_0000;
pub(super) const SRAM_SIZE: usize = 0x4000;

/// 表示無効期間用の黒いGRBiフレームバッファを既定解像度で生成する。
fn blank_scanout() -> Vec<u16> {
    vec![0; 768 * 512]
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Devices {
    pub(super) crtc: Crtc,
    pub(super) video: Video,
    pub(super) dma: Dma,
    pub(super) mfp: Mfp,
    pub(super) rtc: Rtc,
    pub(super) printer: PrinterPort,
    pub(super) system: SystemPort,
    pub(super) audio: AudioSystem,
    pub(super) fdc: Fdc,
    pub(super) hdc: Hdc,
    pub(super) scc: Scc,
    pub(super) ppi: Ppi,
    pub(super) ioc: Vec<u8>,
    /// IOCへ入力されている現在の信号（上位nibble）。
    #[serde(default)]
    pub(super) ioc_signal: u8,
    /// IOCが立ち上がりedgeでlatchedした割り込み要求（下位nibble）。
    #[serde(default)]
    pub(super) ioc_request: u8,
    #[serde(default)]
    pub(super) ioc_ack_count: u64,
    #[serde(default)]
    pub(super) ioc_spurious_ack_count: u64,
    pub(super) midi: MidiBoard,
    pub(super) neptune: NeptuneX,
    pub(super) irq_level: u8,
    pub(super) irq_vector: u8,
}

impl Default for Devices {
    fn default() -> Self {
        Self::new(MachineModel::X68000)
    }
}

impl Devices {
    fn new(model: MachineModel) -> Self {
        Self {
            crtc: Crtc::default(),
            video: Video::default(),
            dma: Dma::new(model),
            mfp: Mfp::default(),
            rtc: Rtc::default(),
            printer: PrinterPort::default(),
            system: SystemPort::new(model),
            audio: AudioSystem::default(),
            fdc: Fdc::default(),
            hdc: Hdc::default(),
            scc: Scc::default(),
            ppi: Ppi::default(),
            ioc: vec![0; 0x2000],
            ioc_signal: 0,
            ioc_request: 0,
            ioc_ack_count: 0,
            ioc_spurious_ack_count: 0,
            midi: MidiBoard::default(),
            neptune: NeptuneX::default(),
            irq_level: 0,
            irq_vector: 0xff,
        }
    }

    /// 物理的に装着された拡張機器（Neptune-X・モデム・ジョイスティック種別）を維持してリセットする。
    fn reset_preserving_attachments(&mut self, model: MachineModel) {
        let neptune_enabled = self.neptune.is_enabled();
        let neptune_gw = self.neptune.virtual_gateway_enabled();
        let neptune_mac = self.neptune.mac();
        let modem_enabled = self.scc.modem_enabled();
        let joy0 = self.ppi.joystick_kind(0);
        let joy1 = self.ppi.joystick_kind(1);

        *self = Self::new(model);

        self.neptune.set_mac(neptune_mac);
        self.neptune.set_virtual_gateway(neptune_gw);
        self.neptune.set_enabled(neptune_enabled);
        self.scc.set_modem_enabled(modem_enabled);
        self.ppi.set_joystick_kind(0, joy0);
        self.ppi.set_joystick_kind(1, joy1);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Bus {
    pub model: MachineModel,
    pub clock_hz: u32,
    pub sample_rate: u32,
    pub ram: Vec<u8>,
    pub gvram: GraphicVram,
    pub tvram: Vec<u8>,
    pub sprite_ram: SpriteBg,
    pub sram: Vec<u8>,
    #[serde(skip, default)]
    pub ipl: Vec<u8>,
    #[serde(skip, default)]
    pub cgrom: Vec<u8>,
    #[serde(skip, default)]
    pub scsi_rom: Vec<u8>,
    pub reset_overlay: bool,
    pub(super) supervisor: bool,
    pub(super) supervisor_limit: u32,
    pub sram_write_enabled: bool,
    pub devices: Devices,
    pub(super) scheduler: Scheduler,
    #[serde(skip, default = "blank_scanout")]
    pub(super) scanout_frame: Vec<u16>,
    #[serde(skip, default)]
    pub(super) scanout_width: u32,
    #[serde(skip, default)]
    pub(super) scanout_height: u32,
    #[serde(skip, default)]
    pub(super) frame_boundary_pending: bool,
    #[serde(skip, default)]
    scanout_started: bool,
    #[serde(skip, default = "default_true")]
    video_dirty_since_clean: bool,
    #[serde(skip, default)]
    video_dirty_this_frame: bool,
    #[serde(skip, default)]
    scanout_clean_frame: bool,
    #[serde(skip, default)]
    pub(super) skip_scanout_render: bool,
    #[serde(skip, default = "default_true")]
    pub(super) irq_dirty: bool,
    #[serde(skip, default)]
    pub(super) cached_irq: u8,
    #[serde(skip, default)]
    pub(super) sram_revision: u64,
    pub(super) accumulated_wait: u32,
    pub(super) first_fault_address: Option<u32>,
    pub(super) last_fault_address: Option<u32>,
    pub(super) fault_count: u64,
    pub media: BTreeMap<DriveId, MediaImage>,
}

impl Bus {
    /// 必要な初期値と依存オブジェクトを設定し、利用可能なインスタンスを構築する。
    pub fn new(config: &MachineConfig, ram_bytes: usize) -> Self {
        Self {
            model: config.model,
            clock_hz: config.model.clock_hz(),
            sample_rate: config.sample_rate,
            ram: vec![0; ram_bytes],
            gvram: GraphicVram::default(),
            tvram: vec![0; TVRAM_SIZE],
            sprite_ram: SpriteBg::default(),
            sram: vec![0; SRAM_SIZE],
            ipl: Vec::new(),
            cgrom: Vec::new(),
            scsi_rom: Vec::new(),
            reset_overlay: true,
            supervisor: true,
            supervisor_limit: RESET_SUPERVISOR_LIMIT,
            sram_write_enabled: false,
            devices: Devices::new(config.model),
            scheduler: Scheduler::new(config.model.clock_hz()),
            scanout_frame: blank_scanout(),
            scanout_width: 768,
            scanout_height: 512,
            frame_boundary_pending: false,
            scanout_started: false,
            video_dirty_since_clean: true,
            video_dirty_this_frame: false,
            scanout_clean_frame: false,
            skip_scanout_render: false,
            irq_dirty: true,
            cached_irq: 0,
            sram_revision: 0,
            accumulated_wait: 0,
            first_fault_address: None,
            last_fault_address: None,
            fault_count: 0,
            media: BTreeMap::new(),
        }
    }

    /// 内部状態をリセットし、関連する周辺機器を起動直後の状態へ戻す。
    pub fn reset(&mut self) {
        self.reset_overlay = true;
        self.supervisor = true;
        self.supervisor_limit = RESET_SUPERVISOR_LIMIT;
        self.sram_write_enabled = false;
        self.devices.reset_preserving_attachments(self.model);
        self.scheduler.reset();
        self.scanout_frame.fill(0);
        self.scanout_width = 768;
        self.scanout_height = 512;
        self.frame_boundary_pending = false;
        self.scanout_started = false;
        self.video_dirty_since_clean = true;
        self.video_dirty_this_frame = false;
        self.scanout_clean_frame = false;
        self.skip_scanout_render = false;
        self.irq_dirty = true;
        self.cached_irq = 0;
        self.accumulated_wait = 0;
        self.first_fault_address = None;
        self.last_fault_address = None;
        self.fault_count = 0;
    }

    /// 起動直後のIPLベクタオーバーレイを解除する。
    pub fn release_reset_overlay(&mut self) {
        self.reset_overlay = false;
    }

    /// 現在のCPUスーパーバイザモードをバス保護判定へ反映する。
    pub fn set_supervisor(&mut self, supervisor: bool) {
        self.supervisor = supervisor;
    }

    /// 映像関連のVRAMまたはレジスタ変更を通知し、静止フレーム省略を解除する。
    #[inline]
    pub(super) fn mark_video_dirty(&mut self) {
        self.video_dirty_since_clean = true;
        self.video_dirty_this_frame = true;
        self.scanout_clean_frame = false;
        self.skip_scanout_render = false;
    }

    /// SRAMの内容が書き換わったことを世代番号へ反映する。
    #[inline]
    pub fn bump_sram_revision(&mut self) {
        self.sram_revision = self.sram_revision.wrapping_add(1);
    }

    /// 現在のSRAM世代番号を返す。
    #[inline]
    pub fn sram_revision(&self) -> u64 {
        self.sram_revision
    }

    // --- 拡張ボード・周辺機器コントロール ---

    pub fn set_neptune_enabled(&mut self, enabled: bool) {
        self.devices.neptune.set_enabled(enabled);
        self.irq_dirty = true;
    }

    pub fn set_virtual_gateway_enabled(&mut self, enabled: bool) {
        self.devices.neptune.set_virtual_gateway(enabled);
    }

    pub fn set_neptune_mac(&mut self, mac: [u8; 6]) {
        self.devices.neptune.set_mac(mac);
    }

    pub fn drain_ethernet_tx(&mut self) -> Vec<Vec<u8>> {
        self.devices.neptune.drain_tx()
    }

    pub fn push_ethernet_rx(&mut self, frame: &[u8]) -> bool {
        let accepted = self.devices.neptune.receive_frame(frame);
        if accepted {
            self.irq_dirty = true;
        }
        accepted
    }

    pub fn neptune_diagnostics(&self) -> (bool, bool, [u8; 6], u64, u64) {
        self.devices.neptune.diagnostics()
    }

    pub fn set_modem_enabled(&mut self, enabled: bool) {
        self.devices.scc.set_modem_enabled(enabled);
        self.irq_dirty = true;
    }

    pub fn set_modem_carrier(&mut self, connected: bool) {
        self.devices.scc.set_modem_carrier(connected);
        self.irq_dirty = true;
    }

    pub fn modem_status(&self) -> (bool, bool) {
        (
            self.devices.scc.modem_enabled(),
            self.devices.scc.modem_online(),
        )
    }

    pub fn drain_serial_tx(&mut self) -> Vec<u8> {
        self.devices.scc.drain_serial_tx()
    }

    pub fn push_serial_rx(&mut self, bytes: &[u8]) {
        self.devices.scc.push_serial_rx(bytes);
        self.irq_dirty = true;
    }

    pub fn drain_modem_events(&mut self) -> Vec<ModemEvent> {
        self.devices.scc.drain_modem_events()
    }

    pub fn set_joystick_kind(&mut self, port: u8, kind: JoystickKind) {
        self.devices.ppi.set_joystick_kind(port, kind);
    }

    pub fn joystick_kind(&self, port: u8) -> JoystickKind {
        self.devices.ppi.joystick_kind(port)
    }

    pub fn drain_printer(&mut self) -> Vec<u8> {
        self.devices.printer.drain()
    }

    pub fn printer_buffered_len(&self) -> usize {
        self.devices.printer.buffered_len()
    }

    /// 経過CPUクロックをデバイス固有クロックへ変換し、タイマーと転送状態を進める。
    pub fn tick(&mut self, cycles: u32) {
        self.devices.mfp.tick(cycles, self.clock_hz);
        if self.devices.rtc.tick(cycles, self.clock_hz) {
            self.devices.mfp.raise(15);
        }
        if self.devices.audio.tick(cycles, self.clock_hz)
            && !self.devices.mfp.gpip_rising_edge(0x08)
        {
            self.devices.mfp.raise(12);
        }
        self.devices.midi.tick(cycles, self.clock_hz);
        self.scheduler.advance_clock(cycles);
        while let Some(event) = self.scheduler.pop_due_event() {
            match event {
                Event::HorizontalSync => {
                    if self.scanout_started && !self.skip_scanout_render {
                        for line in self
                            .devices
                            .crtc
                            .visible_output_lines()
                            .into_iter()
                            .flatten()
                        {
                            if line < self.scanout_height {
                                self.render_scanout_line(line);
                            }
                        }
                    }
                }
                Event::Scanline => self.advance_scanline(),
            }
        }
        self.service_dma(cycles);
        self.irq_dirty = true;
    }

    /// CRTCの1走査線境界を処理し、MFP割り込みと静止フレーム最適化状態を更新する。
    fn advance_scanline(&mut self) {
        let signals = self.devices.crtc.next_scanline();
        if self.devices.crtc.at_visible_start() {
            let (width, height) = self.screen_dimensions();
            let width = width.clamp(1, MAX_SCREEN_WIDTH);
            let height = height.clamp(1, MAX_SCREEN_HEIGHT);
            let needed = (width * height) as usize;
            if self.scanout_clean_frame
                && !self.video_dirty_since_clean
                && (width, height) == (self.scanout_width, self.scanout_height)
                && self.scanout_frame.len() >= needed
            {
                self.skip_scanout_render = true;
            } else {
                self.skip_scanout_render = false;
                self.video_dirty_this_frame = false;
                self.scanout_width = width;
                self.scanout_height = height;
                if self.scanout_frame.len() < needed {
                    self.scanout_frame.resize(needed, 0);
                }
                self.scanout_frame[..needed].fill(0);
            }
            self.scanout_started = true;
        }
        if signals & SIGNAL_HSYNC != 0 {
            self.devices.mfp.raise(0);
        }
        if signals & SIGNAL_RASTER != 0 {
            self.devices.mfp.raise(1);
        }
        if signals & SIGNAL_VDISP_START != 0 && self.devices.mfp.gpip_rising_edge(0x10) {
            self.devices.mfp.timer_a_event();
            self.devices.mfp.raise(9);
        }
        if signals & SIGNAL_VDISP_END != 0 && !self.devices.mfp.gpip_rising_edge(0x10) {
            self.devices.mfp.timer_a_event();
            self.devices.mfp.raise(9);
        }
        if signals & SIGNAL_FRAME_BOUNDARY != 0 && self.scanout_started {
            self.frame_boundary_pending = true;
            self.scanout_started = false;
            if !self.skip_scanout_render {
                if !self.video_dirty_this_frame {
                    self.scanout_clean_frame = true;
                    self.video_dirty_since_clean = false;
                } else {
                    self.scanout_clean_frame = false;
                    self.video_dirty_since_clean = true;
                }
            }
        }
    }

    /// アクティブなHD63450 DMAチャネルをクロック予算内で進める。
    fn service_dma(&mut self, cycles: u32) {
        if !self.devices.dma.has_active_transfer() {
            return;
        }
        let budget = (cycles / 4).clamp(1, 4096);
        for _ in 0..budget {
            let mut progressed = false;
            for channel in 0..4 {
                if let Some(transfer) = self.devices.dma.next_transfer(channel) {
                    if !self.dma_transfer_ready(transfer) {
                        continue;
                    }
                    let success = self.execute_dma_transfer(transfer);
                    let terminal_count = self.devices.dma.complete(transfer, success);
                    if terminal_count
                        && success
                        && (transfer.source == FDC_BASE + 3 || transfer.destination == FDC_BASE + 3)
                    {
                        self.devices.fdc.terminal_count();
                        self.refresh_ioc_requests();
                    }
                    self.service_dma_chain(channel);
                    progressed = true;
                }
            }
            if !progressed {
                break;
            }
        }
    }

    /// DMAチャネルが要求を受けて1単位転送できる状態かを返す。
    fn dma_transfer_ready(&mut self, transfer: Transfer) -> bool {
        if transfer.source == FDC_BASE + 3 {
            return self.devices.fdc.dma_read_ready();
        }
        if transfer.destination == FDC_BASE + 3 {
            return self.devices.fdc.dma_write_ready();
        }
        if transfer.channel == 3 && transfer.destination == ADPCM_BASE + 3 {
            return self.devices.audio.take_adpcm_dma_request();
        }
        true
    }

    /// DMAの1単位転送をバス経由で実行する。
    fn execute_dma_transfer(&mut self, transfer: Transfer) -> bool {
        match transfer.width {
            TransferWidth::Byte => self
                .try_read_byte(transfer.source)
                .and_then(|value| self.try_write_byte(transfer.destination, value)),
            TransferWidth::Word => self
                .try_read_word(transfer.source)
                .and_then(|value| self.try_write_word(transfer.destination, value)),
            TransferWidth::Long => self
                .try_read_long(transfer.source)
                .and_then(|value| self.try_write_long(transfer.destination, value)),
        }
        .is_ok()
    }

    /// HD63450チェインディスクリプタを読み、次の転送アドレスと長さを設定する。
    pub(super) fn service_dma_chain(&mut self, channel: usize) {
        let Some((address, link)) = self.devices.dma.chain_descriptor_request(channel) else {
            return;
        };
        let descriptor = self
            .try_read_long(address)
            .and_then(|mar| {
                self.try_read_word(address.wrapping_add(4))
                    .map(|mtc| (mar, mtc))
            })
            .and_then(|(mar, mtc)| {
                if link {
                    self.try_read_long(address.wrapping_add(6))
                        .map(|next| (mar, mtc, Some(next)))
                } else {
                    Ok((mar, mtc, None))
                }
            });
        match descriptor {
            Ok((mar, mtc, next)) => self
                .devices
                .dma
                .load_chain_descriptor(channel, mar, mtc, next),
            Err(_) => self.devices.dma.chain_failed(channel),
        }
    }

    /// ホスト入力を機種固有のキーボード・マウス・PPI経路へ配送する。
    pub fn input(&mut self, event: InputEvent) {
        self.irq_dirty = true;
        match event {
            InputEvent::Key { scancode, pressed } => {
                if self.devices.system.keyboard_enabled() {
                    let value = if pressed { scancode } else { scancode | 0x80 };
                    self.devices.mfp.receive_keyboard(value);
                }
            }
            InputEvent::MouseMove { dx, dy } => {
                self.devices.scc.move_mouse(dx, dy);
            }
            InputEvent::MouseButton { button, pressed } => {
                self.devices.scc.set_button(button, pressed);
            }
            InputEvent::JoystickButton {
                port,
                button,
                pressed,
            } => {
                self.devices.ppi.set_button(port, button, pressed);
            }
            InputEvent::JoystickAxis { port, axis, value } => {
                self.devices.ppi.set_axis(port, axis, value);
            }
        }
    }

    /// FDDの挿入・排出変化をIOC通知用の割り込み状態へ反映する。
    pub fn notify_media_change(&mut self, drive: DriveId) {
        if let DriveId::Floppy(number) = drive {
            self.refresh_ioc_requests();
            self.devices.fdc.notify_media_change(number);
            self.refresh_ioc_requests();
            self.irq_dirty = true;
        }
    }

    pub fn generate_audio(&mut self, frames: usize, output: &mut Vec<f32>) {
        self.devices
            .audio
            .finish_frame(frames, self.sample_rate, output);
    }

    pub fn begin_audio_frame(&mut self, cycle_budget: u32, sample_frames: usize) {
        self.devices
            .audio
            .begin_frame(cycle_budget, sample_frames, self.sample_rate);
    }

    pub fn set_audio_instruction_offset(&mut self, cycles: u32) {
        self.devices.audio.set_instruction_offset(cycles);
    }

    pub fn drain_midi(&mut self) -> Vec<u8> {
        self.devices.midi.drain()
    }

    pub fn screen_dimensions(&self) -> (u32, u32) {
        self.devices.crtc.dimensions()
    }

    pub fn take_wait_cycles(&mut self) -> u32 {
        std::mem::take(&mut self.accumulated_wait)
    }

    pub fn fault_diagnostics(&self) -> (Option<u32>, Option<u32>, u64) {
        (
            self.first_fault_address,
            self.last_fault_address,
            self.fault_count,
        )
    }

    pub fn fdc_diagnostics(&self) -> (u64, u64, u8, u8, usize) {
        self.devices.fdc.diagnostics()
    }

    pub fn audio_diagnostics(&self) -> (u64, u64, u8, u16) {
        self.devices.audio.diagnostics()
    }

    pub fn adpcm_diagnostics(&self) -> (u64, u64, u64, bool, usize) {
        self.devices.audio.adpcm_diagnostics()
    }

    pub fn fdc_result_status(&self) -> [u8; 3] {
        self.devices.fdc.result_status()
    }

    pub fn fdc_command_parameters(&self) -> [u8; 8] {
        self.devices.fdc.command_parameters()
    }

    pub fn dma_diagnostics(&self, channel: usize) -> (u8, u8, u8, u8, u16, u32, u32) {
        let base = (channel.min(3) as u32) << 6;
        let read_u16 = |high: u32, low: u32| {
            u16::from_be_bytes([
                self.devices.dma.read(base + high),
                self.devices.dma.read(base + low),
            ])
        };
        let read_u32 = |start: u32| {
            u32::from_be_bytes(std::array::from_fn(|index| {
                self.devices.dma.read(base + start + index as u32)
            }))
        };
        (
            self.devices.dma.read(base),
            self.devices.dma.read(base + 1),
            self.devices.dma.read(base + 5),
            self.devices.dma.read(base + 7),
            read_u16(0x0a, 0x0b),
            read_u32(0x0c),
            read_u32(0x14),
        )
    }

    pub fn ram_diagnostics(&self, address: u32, length: usize) -> Vec<u8> {
        let start = address as usize;
        let end = start.saturating_add(length.min(4096)).min(self.ram.len());
        self.ram.get(start..end).unwrap_or_default().to_vec()
    }

    pub fn sprite_diagnostics(&self) -> Vec<(u8, u16, u16, u16, u8)> {
        self.sprite_ram.diagnostics()
    }

    pub fn mouse_buttons_diagnostics(&self) -> u8 {
        self.devices.scc.mouse_buttons()
    }

    pub fn ioc_diagnostics(&self) -> (u8, u8, u8, u8, u32, u64, u64) {
        let vector = self.devices.ioc[3];
        let offset = usize::from(vector) * 4;
        let handler = self
            .ram
            .get(offset..offset + 4)
            .and_then(|bytes| bytes.try_into().ok())
            .map(u32::from_be_bytes)
            .unwrap_or(0);
        (
            self.live_ioc_signal(),
            self.devices.ioc_request,
            self.devices.ioc[1] & 0x0f,
            vector,
            handler,
            self.devices.ioc_ack_count,
            self.devices.ioc_spurious_ack_count,
        )
    }

    pub fn cycles_until_next_event(&self) -> u32 {
        let display = if self.devices.mfp.needs_scanline_boundaries() {
            self.scheduler.cycles_until_next_event()
        } else {
            u32::MAX
        };
        let adpcm = if self.devices.dma.channel_active(3) {
            self.devices
                .audio
                .cycles_until_next_adpcm_dreq(self.clock_hz)
        } else {
            u32::MAX
        };
        display
            .min(adpcm)
            .min(
                self.devices
                    .mfp
                    .cycles_until_next_timer_event(self.clock_hz),
            )
            .min(4096)
    }

    /// 装着済みROMおよび媒体のSHA-256ハッシュ一覧を返す。
    pub fn content_hashes(&self) -> Vec<(String, [u8; 32])> {
        let mut hashes = Vec::new();
        for (name, bytes) in [
            ("rom:ipl", self.ipl.as_slice()),
            ("rom:cgrom", self.cgrom.as_slice()),
            ("rom:scsi", self.scsi_rom.as_slice()),
        ] {
            if !bytes.is_empty() {
                hashes.push((name.to_string(), Sha256::digest(bytes).into()));
            }
        }
        for (drive, image) in &self.media {
            let name = match drive {
                DriveId::Floppy(number) => format!("fdd:{number}"),
                DriveId::HardDisk(number) => format!("hdd:{number}"),
            };
            hashes.push((name, image.digest()));
        }
        hashes
    }

    /// 保存状態へ不変データを再接続し、ハッシュ一致を検証する。
    pub fn reattach_immutable(&mut self, current: &Self) -> bool {
        if self.model != current.model || self.media.len() != current.media.len() {
            return false;
        }
        self.ipl.clone_from(&current.ipl);
        self.cgrom.clone_from(&current.cgrom);
        self.scsi_rom.clone_from(&current.scsi_rom);
        for (drive, media) in &mut self.media {
            let Some(current_media) = current.media.get(drive) else {
                return false;
            };
            if !media.reattach_original(current_media) {
                return false;
            }
        }
        self.devices.video.rebuild_palette_cache();
        self.mark_video_dirty();
        self.irq_dirty = true;
        self.sram_revision = current.sram_revision.wrapping_add(1);
        true
    }
}
