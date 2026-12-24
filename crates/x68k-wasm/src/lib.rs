//! X68000エミュレータのwasm-bindgen API。
#![cfg(target_arch = "wasm32")]

use std::fmt::Write as _;

use wasm_bindgen::prelude::*;
use web_sys::HtmlCanvasElement;
use x68k_core::{
    DriveId, InputEvent, JoystickKind, Machine, MachineConfig, MachineModel, MediaFormat,
    ModemEvent, RomKind, VideoOptions,
};
use x68k_render::{RenderBackend, Renderer};

#[wasm_bindgen]
pub struct WebX68k {
    machine: Machine,
    renderer: Renderer,
    audio_enabled: bool,
    volume: f32,
    midi_enabled: bool,
    last_audio_peak: f32,
    audio_scratch: Vec<f32>,
    last_frame_timestamp: Option<f64>,
    frame_accumulator_ms: f64,
    needs_redraw: bool,
    rendered_revision: u64,
}

#[wasm_bindgen]
impl WebX68k {
    /// canvasと機種名からエミュレータを初期化する。
    pub async fn create(canvas: HtmlCanvasElement, model: String) -> Result<WebX68k, JsValue> {
        console_error_panic_hook::set_once();
        let model = parse_model(&model)?;
        let renderer = Renderer::new_for_canvas(canvas.clone(), canvas.width(), canvas.height())
            .await
            .map_err(js_error)?;
        let mut machine = Machine::new(MachineConfig {
            model,
            // 初代IPLには12MiB構成で媒体なし起動が
            // 致命errorへ入る既知問題がある。また既知gameは9MiBを超えて使わない。
            // 互換性とhost memory消費の両方を優先してWeb版は9MiBとする。
            ram_bytes: 9 * 1024 * 1024,
            ..MachineConfig::default()
        })
        .map_err(js_error)?;
        // Web Audioはユーザー操作まで開始できない。その間の無音PCM生成を省き、
        // guestのtimer/IRQだけを進める。
        machine.set_audio_output_enabled(false);
        Ok(Self {
            machine,
            renderer,
            audio_enabled: false,
            volume: 1.0,
            midi_enabled: false,
            last_audio_peak: 0.0,
            audio_scratch: Vec::new(),
            last_frame_timestamp: None,
            frame_accumulator_ms: 0.0,
            needs_redraw: true,
            rendered_revision: u64::MAX,
        })
    }

    /// 時刻差に対応するエミュレーションを進め、完成フレームをGPUへ転送する。
    pub fn frame(&mut self, timestamp: f64) -> bool {
        const FRAME_MS: f64 = 1000.0 / 60.0;
        // 60Hz VSync の微小な前倒しジッタ（例: 16.3ms）で 1 フレーム飛ばしてしまい
        // AudioWorklet がアンダーラン（プツ音）するのを防ぐ許容幅。
        const JITTER_TOLERANCE_MS: f64 = 1.5;
        let mut advanced = false;
        match self.last_frame_timestamp.replace(timestamp) {
            None => {
                // 初回は即座に1フレーム生成し、黒画面のまま待たせない。
                let before = self.machine.frame_count();
                self.machine.run_frame();
                advanced = self.machine.frame_count() != before;
            }
            Some(previous) => {
                // 高リフレッシュレート画面でも実機時間は60Hzで進める。
                // 1フレーム分の取りこぼし（GCや一時負荷で33ms空いた場合）は最大2フレームまで
                // 追従して音声の途切れ（プツプツ音）を防ぎつつ、長時間の遅延は捨てる。
                let elapsed = if timestamp.is_finite() && previous.is_finite() {
                    (timestamp - previous).clamp(0.0, 100.0)
                } else {
                    FRAME_MS
                };
                self.frame_accumulator_ms = (self.frame_accumulator_ms + elapsed).min(FRAME_MS * 2.5);
                let mut steps = 0u8;
                while steps < 2 && self.frame_accumulator_ms + JITTER_TOLERANCE_MS >= FRAME_MS {
                    let before = self.machine.frame_count();
                    self.machine.run_frame();
                    advanced |= self.machine.frame_count() != before;
                    self.frame_accumulator_ms -= FRAME_MS;
                    steps += 1;
                    if self.machine.is_paused() {
                        self.frame_accumulator_ms = 0.0;
                        break;
                    }
                }
            }
        }
        // 120/144Hz displayでは同じ60Hz frameを2回以上送らない。texture全体の
        // upload、command encoder生成、presentを省けるためGPU/CPU負荷を抑えられる。
        let revision = self.machine.framebuffer_revision();
        if !self.needs_redraw && revision == self.rendered_revision {
            return advanced;
        }
        let upload_needed = revision != self.rendered_revision;
        let dirty_y = if upload_needed && self.rendered_revision.wrapping_add(1) == revision {
            self.machine.framebuffer_dirty_y()
        } else {
            None
        };
        let (width, height) = self.machine.screen_dimensions();
        match self.renderer.render_region(
            self.machine.framebuffer(),
            width,
            height,
            dirty_y,
            upload_needed,
        ) {
            Ok(true) => {
                self.rendered_revision = revision;
                self.needs_redraw = false;
            }
            Ok(false) => {}
            Err(error) => {
                web_sys::console::error_1(&JsValue::from_str(&format!("render error: {error:#}")));
            }
        }
        advanced
    }

    /// 表示サーフェスを新しい物理サイズへ再構成する。
    pub fn resize(&mut self, width: u32, height: u32) {
        self.renderer.resize(width, height);
        self.needs_redraw = true;
    }

    /// 実際に選択されたWebGPUまたはWebGL2バックエンド名を返す。
    pub fn backend_name(&self) -> String {
        match self.renderer.backend() {
            RenderBackend::BrowserWebGpu => "webgpu".to_string(),
            RenderBackend::Gl => "webgl2 (fallback)".to_string(),
            other => format!("{other:?}"),
        }
    }

    /// 動作中のX68000機種プロファイル名を返す。
    pub fn model_name(&self) -> String {
        self.machine.config().model.name().to_string()
    }

    /// 起動後に完了したエミュレーションフレーム数を返す。
    pub fn frame_number(&self) -> u64 {
        self.machine.frame_count()
    }

    /// 現在の論理解像度の横幅をピクセル単位で返す。
    pub fn screen_width(&self) -> u32 {
        self.machine.screen_dimensions().0
    }

    /// 現在の論理解像度の縦幅をピクセル単位で返す。
    pub fn screen_height(&self) -> u32 {
        self.machine.screen_dimensions().1
    }

    /// SRAMの内容が書き換わるたびに増える世代番号を返す。
    pub fn sram_revision(&self) -> u64 {
        self.machine.sram_revision()
    }

    /// 入力データを検証して読み込み、対応する実行状態へ反映する。
    pub fn load_rom(&mut self, kind: String, bytes: &[u8]) -> Result<(), JsValue> {
        let kind = match kind.as_str() {
            "ipl" => RomKind::Ipl,
            "cgrom" => RomKind::CharacterGenerator,
            "scsi" => RomKind::Scsi,
            _ => return Err(JsValue::from_str("unknown ROM kind")),
        };
        self.machine.load_rom(kind, bytes).map_err(js_error)
    }

    /// 現在機種に適合するクリーンルーム互換8KiB SCSI ROMを読み込む。
    pub fn load_builtin_scsi_rom(&mut self) -> Result<(), JsValue> {
        self.machine.load_builtin_scsi_rom().map_err(js_error)
    }

    /// 媒体を検証して対象ドライブへ装着し、アクセス可能な状態にする。
    pub fn mount_media(
        &mut self,
        drive_kind: String,
        drive_number: u8,
        format: String,
        bytes: &[u8],
        write_protected: bool,
    ) -> Result<(), JsValue> {
        self.machine
            .mount_media(
                parse_drive(&drive_kind, drive_number)?,
                parse_format(&format)?,
                bytes,
                write_protected,
            )
            .map_err(js_error)
    }

    /// 媒体を排出し、変更済みイメージを返す。
    pub fn eject_media(
        &mut self,
        drive_kind: String,
        drive_number: u8,
    ) -> Result<Vec<u8>, JsValue> {
        self.machine
            .eject_media(parse_drive(&drive_kind, drive_number)?)
            .map_err(js_error)
    }

    /// 装着中の媒体イメージを書き出す。
    pub fn export_media(&self, drive_kind: String, drive_number: u8) -> Result<Vec<u8>, JsValue> {
        self.machine
            .export_media(parse_drive(&drive_kind, drive_number)?)
            .map_err(js_error)
    }

    /// 内部状態をリセットする。
    pub fn reset(&mut self) {
        self.machine.reset();
        self.last_frame_timestamp = None;
        self.frame_accumulator_ms = 0.0;
        self.needs_redraw = true;
    }

    /// 一時停止状態を設定する。
    pub fn set_paused(&mut self, paused: bool) {
        self.machine.set_paused(paused);
    }

    /// 現在一時停止中かを返す。
    pub fn is_paused(&self) -> bool {
        self.machine.is_paused()
    }

    /// キーボード入力を通知する。
    pub fn set_key(&mut self, scancode: u8, pressed: bool) {
        self.machine.input(InputEvent::Key { scancode, pressed });
    }

    /// マウス相対移動を通知する。
    pub fn set_mouse_delta(&mut self, dx: i16, dy: i16) {
        self.machine.input(InputEvent::MouseMove { dx, dy });
    }

    /// マウスボタン状態を通知する。
    pub fn set_mouse_button(&mut self, button: u8, pressed: bool) {
        self.machine
            .input(InputEvent::MouseButton { button, pressed });
    }

    /// ジョイスティックボタン状態を通知する。
    pub fn set_joystick_button(&mut self, port: u8, button: u8, pressed: bool) {
        self.machine.input(InputEvent::JoystickButton {
            port,
            button,
            pressed,
        });
    }

    /// ジョイスティック軸値を通知する。
    pub fn set_joystick_axis(&mut self, port: u8, axis: u8, value: i16) {
        self.machine
            .input(InputEvent::JoystickAxis { port, axis, value });
    }

    /// ジョイスティックポートの拡張種別（`"standard"` / `"6button"` / `"cyberstick"`）を切り替える。
    pub fn set_joystick_kind(&mut self, port: u8, kind: String) -> Result<(), JsValue> {
        let kind = match kind.to_ascii_lowercase().as_str() {
            "standard" | "2button" => JoystickKind::Standard2Button,
            "6button" | "md6b" => JoystickKind::MegaDrive6Button,
            "cyberstick" | "cz-8nj2" => JoystickKind::CyberStickAnalog,
            _ => return Err(JsValue::from_str("unknown joystick kind")),
        };
        self.machine.set_joystick_kind(port, kind);
        Ok(())
    }

    // --- 拡張ネットワーク（Neptune-X / RS-232C 仮想モデム）およびプリンタ ---

    /// Neptune-X Ethernet ボードの装着状態を切り替える。
    pub fn set_neptune_enabled(&mut self, enabled: bool) {
        self.machine.set_neptune_enabled(enabled);
    }

    /// Neptune-X の組み込み仮想ゲートウェイ（ARP / ICMP Ping / DHCP）を切り替える。
    pub fn set_virtual_gateway_enabled(&mut self, enabled: bool) {
        self.machine.set_virtual_gateway_enabled(enabled);
    }

    /// Neptune-X の MAC アドレス文字列（`52:54:00:68:00:01`）を返す。
    pub fn neptune_mac(&self) -> String {
        let (_, _, mac, _, _) = self.machine.neptune_diagnostics();
        format!(
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
        )
    }

    /// Neptune-X から送信された生 Ethernet フレーム群を `Array<Uint8Array>` として取り出す。
    pub fn drain_ethernet_tx(&mut self) -> js_sys::Array {
        let out = js_sys::Array::new();
        for frame in self.machine.drain_ethernet_tx() {
            out.push(&js_sys::Uint8Array::from(frame.as_slice()));
        }
        out
    }

    /// 外部ブリッジから受信した生 Ethernet フレームを Neptune-X へ投入する。
    pub fn push_ethernet_rx(&mut self, frame: &[u8]) -> bool {
        self.machine.push_ethernet_rx(frame)
    }

    /// Neptune-X の累計送信フレーム数を返す。
    pub fn neptune_tx_packets(&self) -> u64 {
        self.machine.neptune_diagnostics().3
    }

    /// Neptune-X の累計受信フレーム数を返す。
    pub fn neptune_rx_packets(&self) -> u64 {
        self.machine.neptune_diagnostics().4
    }

    /// RS-232C 仮想 Hayes AT モデムの有効・無効を切り替える。
    pub fn set_modem_enabled(&mut self, enabled: bool) {
        self.machine.set_modem_enabled(enabled);
    }

    /// RS-232C 仮想モデムのキャリア状態（外部ブリッジ接続／切断）を通知する。
    pub fn set_modem_carrier(&mut self, connected: bool) {
        self.machine.set_modem_carrier(connected);
    }

    /// RS-232C 仮想モデムがオンライン接続中かを返す。
    pub fn modem_online(&self) -> bool {
        self.machine.modem_status().1
    }

    /// RS-232C (Ch.A) の送信バイト列を `Uint8Array` として取り出す。
    pub fn drain_serial_tx(&mut self) -> js_sys::Uint8Array {
        let bytes = self.machine.drain_serial_tx();
        js_sys::Uint8Array::from(bytes.as_slice())
    }

    /// RS-232C (Ch.A) へ受信バイト列を投入する。
    pub fn push_serial_rx(&mut self, bytes: &[u8]) {
        self.machine.push_serial_rx(bytes);
    }

    /// 仮想モデムのダイヤル／切断イベントを文字列配列（`"dial:<target>"` / `"hangup"`）で取り出す。
    pub fn drain_modem_events(&mut self) -> js_sys::Array {
        let out = js_sys::Array::new();
        for event in self.machine.drain_modem_events() {
            let text = match event {
                ModemEvent::Dial(target) => format!("dial:{target}"),
                ModemEvent::Hangup => "hangup".to_string(),
            };
            out.push(&JsValue::from_str(&text));
        }
        out
    }

    /// セントロニクス・プリンタポートへ蓄積された印字データを取り出す。
    pub fn drain_printer(&mut self) -> Vec<u8> {
        self.machine.drain_printer()
    }

    /// セントロニクス・プリンタポートの未回収バイト数を返す。
    pub fn printer_buffered_len(&self) -> u32 {
        self.machine.printer_buffered_len() as u32
    }

    /// 蓄積済みの音声PCMをWasm側の再アロケーションなしでFloat32Arrayへ取り出す。
    pub fn drain_audio(&mut self) -> js_sys::Float32Array {
        let samples = self.machine.audio_samples();
        if samples.is_empty() {
            return js_sys::Float32Array::new_with_length(0);
        }
        let volume = self.volume;
        let mut peak = 0.0f32;
        let out = if self.audio_enabled {
            self.audio_scratch.clear();
            self.audio_scratch.reserve(samples.len());
            for &sample in samples {
                let scaled = sample * volume;
                peak = peak.max(scaled.abs());
                self.audio_scratch.push(scaled);
            }
            js_sys::Float32Array::from(self.audio_scratch.as_slice())
        } else {
            for &sample in samples {
                peak = peak.max((sample * volume).abs());
            }
            js_sys::Float32Array::new_with_length(0)
        };
        self.last_audio_peak = peak;
        self.machine.clear_audio();
        out
    }

    /// 蓄積済みのMIDI出力バイト列を取り出す。
    pub fn drain_midi(&mut self) -> Vec<u8> {
        let bytes = self.machine.drain_midi();
        if self.midi_enabled { bytes } else { Vec::new() }
    }

    /// 音声出力の有効・無効を切り替える。
    pub fn set_audio_enabled(&mut self, enabled: bool) {
        self.audio_enabled = enabled;
        self.machine.set_audio_output_enabled(enabled);
    }

    /// マスター音量を設定する。
    pub fn set_volume(&mut self, volume: f32) {
        self.volume = if volume.is_finite() {
            volume.clamp(0.0, 1.0)
        } else {
            1.0
        };
    }

    /// MIDI出力の有効・無効を切り替える。
    pub fn set_midi_enabled(&mut self, enabled: bool) {
        self.midi_enabled = enabled;
    }

    /// CRT表示オプションを更新する。
    pub fn set_video_options(
        &mut self,
        crt_enabled: bool,
        scanline_strength: f32,
        mask_strength: f32,
        curvature: f32,
    ) {
        let options = VideoOptions {
            crt_enabled,
            scanline_strength,
            mask_strength,
            curvature,
        };
        self.machine.set_video_options(options);
        self.renderer
            .set_crt_options(crt_enabled, scanline_strength, mask_strength, curvature);
        self.needs_redraw = true;
    }

    /// 保存状態を書き出す。
    pub fn save_state(&self) -> Result<Vec<u8>, JsValue> {
        self.machine.save_state().map_err(js_error)
    }

    /// 保存状態を復元する。
    pub fn load_state(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        self.machine.load_state(bytes).map_err(js_error)?;
        self.needs_redraw = true;
        Ok(())
    }

    /// SRAMの内容を書き出す。
    pub fn export_sram(&self) -> Vec<u8> {
        self.machine.sram().to_vec()
    }

    /// SRAMの内容を復元する。
    pub fn load_sram(&mut self, bytes: &[u8]) -> Result<(), JsValue> {
        self.machine.load_sram(bytes).map_err(js_error)
    }

    /// 現在の実行状態とROM/媒体ハッシュを診断用JSONとして返す。
    pub fn diagnostics(&self) -> String {
        let (width, height) = self.machine.screen_dimensions();
        let (cpu_pc, cpu_sr, cpu_stopped, cpu_sp, exception_pc) = self.machine.cpu_diagnostics();
        let (first_bus_fault, last_bus_fault, bus_fault_count) =
            self.machine.bus_fault_diagnostics();
        let (fdc_commands, fdc_sector_reads, fdc_command, fdc_status, fdc_output) =
            self.machine.fdc_diagnostics();
        let (adpcm_writes, adpcm_starts, adpcm_dma_transfers, adpcm_playing, adpcm_buffered) =
            self.machine.adpcm_diagnostics();
        let [fdc_st0, fdc_st1, fdc_st2] = self.machine.fdc_result_status();
        let (neptune_enabled, _, _, neptune_tx_packets, neptune_rx_packets) =
            self.machine.neptune_diagnostics();
        let (modem_enabled, modem_online) = self.machine.modem_status();

        let mut json = JsonObject::new();
        json.str_field("version", env!("CARGO_PKG_VERSION"));
        json.str_field("build", option_env!("GITHUB_SHA").unwrap_or("local"));
        json.str_field("model", self.machine.config().model.name());
        json.str_field("backend", &self.backend_name());
        json.num_field("frame", self.machine.frame_count());
        json.num_field("width", width);
        json.num_field("height", height);
        json.num_field("cpu_pc", cpu_pc);
        json.num_field("cpu_sr", cpu_sr);
        json.bool_field("cpu_stopped", cpu_stopped);
        json.num_field("cpu_sp", cpu_sp);
        json.opt_u32_field("exception_pc", exception_pc);
        json.opt_u32_field("first_bus_fault", first_bus_fault);
        json.opt_u32_field("last_bus_fault", last_bus_fault);
        json.num_field("bus_fault_count", bus_fault_count);
        json.num_field("fdc_commands", fdc_commands);
        json.num_field("fdc_sector_reads", fdc_sector_reads);
        json.num_field("fdc_command", fdc_command);
        json.num_field("fdc_status", fdc_status);
        json.num_field("fdc_output", fdc_output);
        json.num_field("fdc_st0", fdc_st0);
        json.num_field("fdc_st1", fdc_st1);
        json.num_field("fdc_st2", fdc_st2);
        json.num_field("adpcm_writes", adpcm_writes);
        json.num_field("adpcm_starts", adpcm_starts);
        json.num_field("adpcm_dma_transfers", adpcm_dma_transfers);
        json.bool_field("adpcm_playing", adpcm_playing);
        json.num_field("adpcm_buffered", adpcm_buffered);
        json.num_field("mouse_buttons", self.machine.mouse_buttons_diagnostics());
        json.str_field("frame_sha256", &hex(&self.machine.framebuffer_hash()));
        json.num_field("audio_peak", self.last_audio_peak);
        json.bool_field("neptune_enabled", neptune_enabled);
        json.num_field("neptune_tx_packets", neptune_tx_packets);
        json.num_field("neptune_rx_packets", neptune_rx_packets);
        json.bool_field("modem_enabled", modem_enabled);
        json.bool_field("modem_online", modem_online);
        json.num_field("printer_buffered", self.machine.printer_buffered_len());

        let hashes = self
            .machine
            .content_hashes()
            .into_iter()
            .map(|(slot, hash)| format!("{{\"slot\":\"{slot}\",\"sha256\":\"{}\"}}", hex(&hash)))
            .collect::<Vec<_>>()
            .join(",");
        json.raw_field("content", &format!("[{hashes}]"));
        json.finish()
    }
}

/// 依存クレートを増やさずに診断JSONを安全に組み立てる軽量ビルダー。
struct JsonObject {
    buf: String,
    first: bool,
}

impl JsonObject {
    fn new() -> Self {
        Self {
            buf: String::from("{"),
            first: true,
        }
    }

    fn push_key(&mut self, key: &str) {
        if !self.first {
            self.buf.push(',');
        }
        self.first = false;
        let _ = write!(self.buf, "\"{key}\":");
    }

    fn str_field(&mut self, key: &str, value: &str) {
        self.push_key(key);
        self.buf.push('"');
        for ch in value.chars() {
            match ch {
                '"' => self.buf.push_str("\\\""),
                '\\' => self.buf.push_str("\\\\"),
                c => self.buf.push(c),
            }
        }
        self.buf.push('"');
    }

    fn num_field(&mut self, key: &str, value: impl std::fmt::Display) {
        self.push_key(key);
        let _ = write!(self.buf, "{value}");
    }

    fn bool_field(&mut self, key: &str, value: bool) {
        self.push_key(key);
        self.buf.push_str(if value { "true" } else { "false" });
    }

    fn opt_u32_field(&mut self, key: &str, value: Option<u32>) {
        self.push_key(key);
        match value {
            Some(v) => {
                let _ = write!(self.buf, "{v}");
            }
            None => self.buf.push_str("null"),
        }
    }

    fn raw_field(&mut self, key: &str, raw: &str) {
        self.push_key(key);
        self.buf.push_str(raw);
    }

    fn finish(mut self) -> String {
        self.buf.push('}');
        self.buf
    }
}

/// バイト列を小文字16進文字列へ変換する。
fn hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut output = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        output.push(DIGITS[usize::from(byte >> 4)] as char);
        output.push(DIGITS[usize::from(byte & 0x0f)] as char);
    }
    output
}

fn parse_model(value: &str) -> Result<MachineModel, JsValue> {
    match value.to_ascii_lowercase().as_str() {
        "x68000" | "10mhz" => Ok(MachineModel::X68000),
        "xvi" | "x68000-xvi" | "16mhz" => Ok(MachineModel::X68000Xvi),
        "x68030" | "25mhz" => Ok(MachineModel::X68030),
        _ => Err(JsValue::from_str("unknown machine model")),
    }
}

fn parse_drive(kind: &str, number: u8) -> Result<DriveId, JsValue> {
    match kind {
        "floppy" => Ok(DriveId::Floppy(number)),
        "hard-disk" => Ok(DriveId::HardDisk(number)),
        _ => Err(JsValue::from_str("unknown drive kind")),
    }
}

fn parse_format(value: &str) -> Result<MediaFormat, JsValue> {
    match value.to_ascii_lowercase().as_str() {
        // .2HDはXDFと同じ1232KiB raw 2HD imageとして流通している別拡張子。
        "xdf" | "2hd" => Ok(MediaFormat::Xdf),
        "dim" => Ok(MediaFormat::Dim),
        "d88" | "88d" => Ok(MediaFormat::D88),
        "hdf" => Ok(MediaFormat::Hdf),
        _ => Err(JsValue::from_str("unknown media format")),
    }
}

fn js_error(error: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&error.to_string())
}
