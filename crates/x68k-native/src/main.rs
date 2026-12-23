//! X68000 エミュレータのネイティブデバッグランナー。
//!
//! ブラウザを介さずにコアを高速に動かし、デバッグやプロファイリングを
//! 可能にする。描画は `x68k-render` (wgpu) を使用する。

mod io;
mod keyboard;

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, ElementState, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop};
use winit::keyboard::PhysicalKey;
use winit::window::{Window, WindowId};
use x68k_core::{
    DriveId, InputEvent, JoystickKind, Machine, MachineConfig, MachineModel, MediaFormat, RomKind,
};
use x68k_render::Renderer;

use crate::io::{AudioOutput, MidiOutput};
use crate::keyboard::KeyboardState;

struct CliOptions {
    model: MachineModel,
    official: bool,
    ipl: Option<String>,
    cgrom: Option<String>,
    scsi: Option<String>,
    builtin_scsi: bool,
    fdd0: Option<String>,
    hdd0: Option<String>,
    neptune: bool,
    virtual_gateway: bool,
    modem: bool,
    joystick: JoystickKind,
}

impl Default for CliOptions {
    fn default() -> Self {
        Self {
            model: MachineModel::X68000,
            official: false,
            ipl: None,
            cgrom: None,
            scsi: None,
            builtin_scsi: false,
            fdd0: None,
            hdd0: None,
            neptune: false,
            virtual_gateway: true,
            modem: false,
            joystick: JoystickKind::Standard2Button,
        }
    }
}

/// コマンドライン引数から機種および拡張ボード・アセット設定を読み取る。
fn parse_cli_options() -> CliOptions {
    let mut opts = CliOptions::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--official" => opts.official = true,
            "--ipl" => opts.ipl = args.next(),
            "--cgrom" => opts.cgrom = args.next(),
            "--scsi" => opts.scsi = args.next(),
            "--builtin-scsi" => opts.builtin_scsi = true,
            "--fdd0" => opts.fdd0 = args.next(),
            "--hdd0" => opts.hdd0 = args.next(),
            "--neptune" => opts.neptune = true,
            "--no-gateway" => opts.virtual_gateway = false,
            "--modem" => opts.modem = true,
            "--model" => {
                if let Some(val) = args.next() {
                    opts.model = match val.to_ascii_lowercase().as_str() {
                        "xvi" | "16mhz" => MachineModel::X68000Xvi,
                        "x68030" | "25mhz" => MachineModel::X68030,
                        _ => MachineModel::X68000,
                    };
                }
            }
            "--joystick" => {
                if let Some(val) = args.next() {
                    opts.joystick = match val.to_ascii_lowercase().as_str() {
                        "6button" | "md6b" => JoystickKind::MegaDrive6Button,
                        "cyberstick" | "cz-8nj2" => JoystickKind::CyberStickAnalog,
                        _ => JoystickKind::Standard2Button,
                    };
                }
            }
            _ => {}
        }
    }
    opts
}

/// CLIオプションで指定されたROMおよび媒体をマシンへ自動ロードする。
fn load_cli_assets(machine: &mut Machine, opts: &CliOptions) -> anyhow::Result<()> {
    if let Some(path) = &opts.cgrom {
        machine.load_rom(RomKind::CharacterGenerator, &std::fs::read(path)?)?;
    }
    if let Some(path) = &opts.scsi {
        machine.load_rom(RomKind::Scsi, &std::fs::read(path)?)?;
    } else if opts.builtin_scsi || opts.hdd0.is_some() {
        machine.load_builtin_scsi_rom()?;
    }
    if let Some(path) = &opts.hdd0 {
        machine.mount_media(
            DriveId::HardDisk(0),
            MediaFormat::Hdf,
            &std::fs::read(path)?,
            false,
        )?;
    }
    if let Some(path) = &opts.fdd0 {
        let format = match path.rsplit('.').next().map(str::to_ascii_lowercase).as_deref() {
            Some("dim") => MediaFormat::Dim,
            Some("d88" | "88d") => MediaFormat::D88,
            _ => MediaFormat::Xdf,
        };
        machine.mount_media(DriveId::Floppy(0), format, &std::fs::read(path)?, false)?;
    }
    if let Some(path) = &opts.ipl {
        machine.load_rom(RomKind::Ipl, &std::fs::read(path)?)?;
    } else if opts.official {
        let ipl_file = match opts.model {
            MachineModel::X68000 => "IPLROM.DAT",
            MachineModel::X68000Xvi => "IPLROMXV.DAT",
            MachineModel::X68030 => "IPLROM30.DAT",
        };
        let sharp_dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../web/public/sharp");
        if opts.fdd0.is_none() {
            let disk = std::fs::read(sharp_dir.join("HUMAN302.XDF"))?;
            machine.mount_media(DriveId::Floppy(0), MediaFormat::Xdf, &disk, true)?;
        }
        let ipl = std::fs::read(sharp_dir.join(ipl_file))?;
        machine.load_rom(RomKind::Ipl, &ipl)?;
    }
    Ok(())
}

struct App {
    machine: Machine,
    display_handle: Option<winit::event_loop::OwnedDisplayHandle>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    audio: Option<AudioOutput>,
    midi: Option<MidiOutput>,
    next_frame: Instant,
    keyboard: KeyboardState,
    pressed_mouse_buttons: HashSet<u8>,
    rendered_revision: u64,
    needs_redraw: bool,
}

impl App {
    /// フォーカス喪失時に押下中のキー・マウスボタンをすべて解放する。
    fn release_all_inputs(&mut self) {
        for scancode in self.keyboard.drain() {
            self.machine.input(InputEvent::Key {
                scancode,
                pressed: false,
            });
        }
        for button in self.pressed_mouse_buttons.drain() {
            self.machine.input(InputEvent::MouseButton {
                button,
                pressed: false,
            });
        }
    }

    /// 1フレーム実行後に映像・音声・MIDI出力を各サブシステムへ反映する。
    fn step_and_present(&mut self) {
        self.machine.run_frame();
        if let Some(audio) = &self.audio {
            audio.enqueue(self.machine.audio_samples());
        }
        self.machine.clear_audio();
        let midi = self.machine.drain_midi();
        if let Some(output) = &mut self.midi {
            output.send(midi);
        }
        let revision = self.machine.framebuffer_revision();
        if !self.needs_redraw && revision == self.rendered_revision {
            return;
        }
        let upload_needed = revision != self.rendered_revision;
        let dirty_y = if upload_needed && self.rendered_revision.wrapping_add(1) == revision {
            self.machine.framebuffer_dirty_y()
        } else {
            None
        };
        let (width, height) = self.machine.screen_dimensions();
        if let Some(renderer) = &mut self.renderer {
            match renderer.render_region(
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
                    log::error!("render error: {error:#}");
                }
            }
        }
    }
}

impl ApplicationHandler for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }

        let attributes = Window::default_attributes()
            .with_title("wasm-68k (native)")
            .with_inner_size(winit::dpi::LogicalSize::new(768.0, 512.0));
        let window = Arc::new(
            event_loop
                .create_window(attributes)
                .expect("failed to create window"),
        );

        let size = window.inner_size();
        let display = self
            .display_handle
            .take()
            .map(|handle| Box::new(handle) as Box<dyn wgpu_types::WgpuHasDisplayHandle>);
        let renderer = pollster::block_on(Renderer::new_with_display(
            window.clone(),
            display,
            size.width,
            size.height,
        ))
        .expect("failed to initialize renderer");

        self.window = Some(window);
        self.renderer = Some(renderer);
        self.next_frame = Instant::now();
        if let Some(window) = &self.window {
            window.request_redraw();
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            WindowEvent::Focused(false) => self.release_all_inputs(),
            WindowEvent::Resized(size) => {
                if let Some(renderer) = &mut self.renderer {
                    renderer.resize(size.width, size.height);
                    self.needs_redraw = true;
                }
            }
            WindowEvent::RedrawRequested => {
                self.step_and_present();
                const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 60);
                self.next_frame += FRAME;
                let now = Instant::now();
                if now.saturating_duration_since(self.next_frame) > Duration::from_millis(250) {
                    self.next_frame = now + FRAME;
                }
                event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_frame));
            }
            WindowEvent::KeyboardInput { event, .. } => {
                let PhysicalKey::Code(code) = event.physical_key else {
                    return;
                };
                let scancode = match event.state {
                    ElementState::Pressed => self.keyboard.press(code),
                    ElementState::Released => self.keyboard.release(code),
                };
                if let Some(scancode) = scancode {
                    self.machine.input(InputEvent::Key {
                        scancode,
                        pressed: event.state == ElementState::Pressed,
                    });
                }
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let button = match button {
                    MouseButton::Left => Some(0),
                    MouseButton::Right => Some(1),
                    MouseButton::Middle => Some(2),
                    _ => None,
                };
                if let Some(button) = button {
                    if state == ElementState::Pressed {
                        self.pressed_mouse_buttons.insert(button);
                    } else {
                        self.pressed_mouse_buttons.remove(&button);
                    }
                    self.machine.input(InputEvent::MouseButton {
                        button,
                        pressed: state == ElementState::Pressed,
                    });
                }
            }
            _ => {}
        }
    }

    fn device_event(
        &mut self,
        _event_loop: &ActiveEventLoop,
        _device_id: winit::event::DeviceId,
        event: DeviceEvent,
    ) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event {
            self.machine.input(InputEvent::MouseMove {
                dx: dx.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
                dy: dy.round().clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16,
            });
        }
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        if now >= self.next_frame {
            if let Some(window) = &self.window {
                window.request_redraw();
            }
        } else {
            event_loop.set_control_flow(ControlFlow::WaitUntil(self.next_frame));
        }
    }
}

fn main() -> anyhow::Result<()> {
    env_logger::init();
    let opts = parse_cli_options();

    let event_loop = EventLoop::new()?;
    let audio = match AudioOutput::new() {
        Ok(audio) => Some(audio),
        Err(error) => {
            log::warn!("audio output disabled: {error:#}");
            None
        }
    };
    let mut config = MachineConfig {
        model: opts.model,
        ram_bytes: if opts.official {
            9 * 1024 * 1024
        } else {
            MachineConfig::default().ram_bytes
        },
        ..MachineConfig::default()
    };
    if let Some(audio) = &audio {
        config.sample_rate = audio.sample_rate;
    }
    let midi = match MidiOutput::new() {
        Ok(midi) => Some(midi),
        Err(error) => {
            log::info!("MIDI output disabled: {error:#}");
            None
        }
    };
    let mut machine = Machine::new(config)?;
    machine.set_audio_output_enabled(audio.is_some());
    machine.set_neptune_enabled(opts.neptune);
    machine.set_virtual_gateway_enabled(opts.virtual_gateway);
    machine.set_modem_enabled(opts.modem);
    machine.set_joystick_kind(0, opts.joystick);
    load_cli_assets(&mut machine, &opts)?;

    let mut app = App {
        machine,
        // GLES バックエンドでサーフェスを作るために必要 (取り出しは resumed 時)
        display_handle: Some(event_loop.owned_display_handle()),
        window: None,
        renderer: None,
        audio,
        midi,
        next_frame: Instant::now(),
        keyboard: KeyboardState::default(),
        pressed_mouse_buttons: HashSet::new(),
        rendered_revision: u64::MAX,
        needs_redraw: true,
    };
    event_loop.run_app(&mut app)?;
    Ok(())
}
