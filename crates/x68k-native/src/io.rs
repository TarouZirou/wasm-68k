//! ネイティブランナー向けのSDL2音声出力およびmidir MIDI出力。

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use sdl2::audio::{AudioCallback, AudioDevice, AudioSpecDesired};

pub(crate) struct MidiOutput {
    connection: midir::MidiOutputConnection,
    parser: MidiParser,
}

impl MidiOutput {
    /// 利用可能な先頭MIDIポートを開いて出力オブジェクトを構築する。
    pub(crate) fn new() -> anyhow::Result<Self> {
        let output = midir::MidiOutput::new("wasm-68k")?;
        let port = output
            .ports()
            .into_iter()
            .next()
            .ok_or_else(|| anyhow::anyhow!("MIDI output port is not available"))?;
        let name = output.port_name(&port)?;
        let connection = output
            .connect(&port, "wasm-68k output")
            .map_err(|error| anyhow::anyhow!(error.to_string()))?;
        log::info!("MIDI output: {name}");
        Ok(Self {
            connection,
            parser: MidiParser::default(),
        })
    }

    /// MIDIバイト列をメッセージ境界で分割し、ネイティブ出力ポートへ送信する。
    pub(crate) fn send(&mut self, bytes: Vec<u8>) {
        for message in self.parser.push(&bytes) {
            if let Err(error) = self.connection.send(&message) {
                log::warn!("MIDI send failed: {error}");
            }
        }
    }
}

#[derive(Default)]
struct MidiParser {
    running_status: Option<u8>,
    message: Vec<u8>,
    expected: usize,
    sysex: bool,
}

impl MidiParser {
    /// 生バイト列をMIDIメッセージ単位に組み立てて返す。
    fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        let mut complete = Vec::new();
        for &byte in bytes {
            if byte >= 0xf8 {
                complete.push(vec![byte]);
                continue;
            }
            if self.sysex {
                self.message.push(byte);
                if byte == 0xf7 {
                    complete.push(std::mem::take(&mut self.message));
                    self.sysex = false;
                }
                continue;
            }
            if byte & 0x80 != 0 {
                self.message.clear();
                self.message.push(byte);
                self.expected = midi_message_length(byte);
                self.sysex = byte == 0xf0;
                self.running_status = (byte < 0xf0).then_some(byte);
                if self.expected == 1 {
                    complete.push(std::mem::take(&mut self.message));
                }
                continue;
            }
            if self.message.is_empty()
                && let Some(status) = self.running_status
            {
                self.message.push(status);
                self.expected = midi_message_length(status);
            }
            if !self.message.is_empty() {
                self.message.push(byte);
                if self.message.len() == self.expected {
                    complete.push(std::mem::take(&mut self.message));
                }
            }
        }
        complete
    }
}

/// MIDIステータスバイトからメッセージ全体のバイト数を返す。
fn midi_message_length(status: u8) -> usize {
    match status {
        0x80..=0xbf | 0xe0..=0xef | 0xf2 => 3,
        0xc0..=0xdf | 0xf1 | 0xf3 => 2,
        0xf0 => usize::MAX,
        _ => 1,
    }
}

/// コアが生成したインターリーブ stereo PCM をSDL2再生デバイスへ橋渡しする。
pub(crate) struct AudioOutput {
    state: Arc<Mutex<AudioQueueState>>,
    _sdl: sdl2::Sdl,
    _device: AudioDevice<QueueCallback>,
    pub(crate) sample_rate: u32,
}

const CROSSFADE_SAMPLES: usize = 32;

struct AudioQueueState {
    queue: VecDeque<f32>,
    target_frames: usize,
    max_frames: usize,
    read_frac: f32,
    smoothed_fill: f32,
    last_left: f32,
    last_right: f32,
    underrun_active: bool,
    fade_remaining: usize,
    fade_from_left: f32,
    fade_from_right: f32,
}

impl AudioQueueState {
    fn new(sample_rate: u32) -> Self {
        let target_frames = ((sample_rate as usize) / 25).max(512); // 約 40ms
        let max_frames = ((sample_rate as usize) / 10).max(target_frames * 2); // 約 100ms
        Self {
            queue: VecDeque::with_capacity(max_frames * 2 + 2048),
            target_frames,
            max_frames,
            read_frac: 0.0,
            smoothed_fill: target_frames as f32,
            last_left: 0.0,
            last_right: 0.0,
            underrun_active: false,
            fade_remaining: 0,
            fade_from_left: 0.0,
            fade_from_right: 0.0,
        }
    }

    fn arm_crossfade(&mut self) {
        self.fade_from_left = self.last_left;
        self.fade_from_right = self.last_right;
        self.fade_remaining = CROSSFADE_SAMPLES;
    }

    fn enqueue(&mut self, samples: &[f32]) {
        self.queue.extend(samples.iter().copied());
        let queued_frames = self.queue.len() / 2;
        if queued_frames > self.max_frames {
            // 復帰時などに溜まった古い音をクロスフェード付きで目標遅延へ戻す。
            self.arm_crossfade();
            let drop_frames = queued_frames - self.target_frames;
            self.queue.drain(..drop_frames * 2);
            self.read_frac = 0.0;
            self.smoothed_fill = self.target_frames as f32;
        }
    }
}

struct QueueCallback {
    state: Arc<Mutex<AudioQueueState>>,
    channels: usize,
}

impl AudioCallback for QueueCallback {
    type Channel = f32;

    /// SDL2再生コールバックとしてキューからPCMを出力バッファへ書き出す。
    fn callback(&mut self, output: &mut [f32]) {
        write_audio(output, self.channels, &self.state);
    }
}

impl AudioOutput {
    /// SDL2ステレオ48kHz低遅延再生デバイスを開いて開始する。
    pub(crate) fn new() -> anyhow::Result<Self> {
        let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
        let audio = sdl.audio().map_err(anyhow::Error::msg)?;
        let desired = AudioSpecDesired {
            freq: Some(48_000),
            channels: Some(2),
            // 512サンプル (~10.6ms @ 48kHz) でデバイス側バッファ遅延を抑える。
            samples: Some(512),
        };
        let state = Arc::new(Mutex::new(AudioQueueState::new(48_000)));
        let callback_state = Arc::clone(&state);
        let device = audio
            .open_playback(None, &desired, move |spec| {
                if let Ok(mut guard) = callback_state.lock() {
                    let rate = spec.freq.max(1) as u32;
                    guard.target_frames = ((rate as usize) / 25).max(512);
                    guard.max_frames = ((rate as usize) / 10).max(guard.target_frames * 2);
                    guard.smoothed_fill = guard.target_frames as f32;
                }
                QueueCallback {
                    state: callback_state,
                    channels: usize::from(spec.channels),
                }
            })
            .map_err(anyhow::Error::msg)?;
        let sample_rate = device.spec().freq.max(1) as u32;
        log::info!(
            "audio output: {} Hz, {} channels, {} samples",
            sample_rate,
            device.spec().channels,
            device.spec().samples
        );
        device.resume();

        Ok(Self {
            state,
            _sdl: sdl,
            _device: device,
            sample_rate,
        })
    }

    /// コアで生成されたPCMサンプルを再生キューへ追加する。
    pub(crate) fn enqueue(&self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        if let Ok(mut guard) = self.state.lock() {
            guard.enqueue(samples);
        }
    }
}

/// 再生キューから動的レート制御 (DRC) ＋デクリック補間で滑らかなPCMを書き込む。
fn write_audio(output: &mut [f32], channels: usize, state: &Mutex<AudioQueueState>) {
    let Ok(mut guard) = state.lock() else {
        output.fill(0.0);
        return;
    };
    let queued_frames = guard.queue.len() / 2;
    guard.smoothed_fill += (queued_frames as f32 - guard.smoothed_fill) * 0.02;
    let target = guard.target_frames.max(1) as f32;
    let error = ((guard.smoothed_fill - target) / target).clamp(-1.0, 1.0);
    let step = 1.0 + error * 0.012;

    for frame in output.chunks_mut(channels) {
        let available_frames = guard.queue.len() / 2;
        let (left, right) = if available_frames <= 1 {
            guard.underrun_active = true;
            guard.read_frac = 0.0;
            guard.last_left *= 0.96;
            guard.last_right *= 0.96;
            (guard.last_left, guard.last_right)
        } else {
            if guard.underrun_active {
                guard.underrun_active = false;
                guard.arm_crossfade();
            }
            let l0 = guard.queue[0];
            let r0 = guard.queue[1];
            let l1 = guard.queue[2];
            let r1 = guard.queue[3];
            let frac = guard.read_frac;
            let mut l = l0 + (l1 - l0) * frac;
            let mut r = r0 + (r1 - r0) * frac;
            if guard.fade_remaining > 0 {
                let blend =
                    (CROSSFADE_SAMPLES - guard.fade_remaining + 1) as f32 / CROSSFADE_SAMPLES as f32;
                l = guard.fade_from_left + (l - guard.fade_from_left) * blend;
                r = guard.fade_from_right + (r - guard.fade_from_right) * blend;
                guard.fade_remaining -= 1;
            }
            guard.last_left = l;
            guard.last_right = r;

            guard.read_frac += step;
            let advance = guard.read_frac as usize;
            if advance > 0 {
                let consume = advance.min(available_frames - 1);
                guard.queue.drain(..consume * 2);
                guard.read_frac -= advance as f32;
            }
            (l, r)
        };
        if channels == 1 {
            frame[0] = (left + right) * 0.5;
        } else {
            frame[0] = left;
            frame[1] = right;
            for sample in &mut frame[2..] {
                *sample = (left + right) * 0.5;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// 過剰供給・ドリフト発生時でも音声キュー遅延が目標値付近 (約40ms) に収束し不連続が起きないことを検証する。
    fn audio_queue_bounds_latency_and_tracks_target_with_drc() {
        let state = Mutex::new(AudioQueueState::new(48_000));
        let frame_pcm = vec![0.25f32; 800 * 2]; // 16.67ms @ 48kHz
        let mut out = vec![0.0f32; 512 * 2];
        // 一時的に 200ms 分まとめて投入しても、目標遅延 (~40ms) へ即座に圧縮される。
        for _ in 0..12 {
            state.lock().unwrap().enqueue(&frame_pcm);
        }
        assert!(state.lock().unwrap().queue.len() / 2 <= 4_800);

        // 0.5% 速い供給が続いても DRC により遅延が蓄積せず目標付近に収まる。
        let fast_pcm = vec![0.25f32; 515 * 2];
        for _ in 0..250 {
            state.lock().unwrap().enqueue(&fast_pcm);
            write_audio(&mut out, 2, &state);
        }
        let final_frames = state.lock().unwrap().queue.len() / 2;
        assert!(
            (1_400..=3_200).contains(&final_frames),
            "expected latency near 40ms (1920 frames), got {final_frames}"
        );
    }
}
