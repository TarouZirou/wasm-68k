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
    queue: Arc<Mutex<VecDeque<f32>>>,
    _sdl: sdl2::Sdl,
    _device: AudioDevice<QueueCallback>,
    pub(crate) sample_rate: u32,
}

struct QueueCallback {
    queue: Arc<Mutex<VecDeque<f32>>>,
    channels: usize,
}

impl AudioCallback for QueueCallback {
    type Channel = f32;

    /// SDL2再生コールバックとしてキューからPCMを出力バッファへ書き出す。
    fn callback(&mut self, output: &mut [f32]) {
        write_audio(output, self.channels, &self.queue);
    }
}

impl AudioOutput {
    /// SDL2ステレオ48kHz再生デバイスを開いて開始する。
    pub(crate) fn new() -> anyhow::Result<Self> {
        let sdl = sdl2::init().map_err(anyhow::Error::msg)?;
        let audio = sdl.audio().map_err(anyhow::Error::msg)?;
        let queue = Arc::new(Mutex::new(VecDeque::with_capacity(48_000)));
        let callback_queue = Arc::clone(&queue);
        let desired = AudioSpecDesired {
            freq: Some(48_000),
            channels: Some(2),
            samples: Some(1024),
        };
        let device = audio
            .open_playback(None, &desired, move |spec| QueueCallback {
                queue: callback_queue,
                channels: usize::from(spec.channels),
            })
            .map_err(anyhow::Error::msg)?;
        let sample_rate = device.spec().freq.max(1) as u32;
        log::info!(
            "audio output: {} Hz, {} channels",
            sample_rate,
            device.spec().channels
        );
        device.resume();

        Ok(Self {
            queue,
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
        let Ok(mut queue) = self.queue.lock() else {
            return;
        };
        // 描画停止後の復帰時などに古い音が長く残らないよう、最大1秒に制限する。
        let capacity = self.sample_rate as usize * 2;
        let overflow = queue
            .len()
            .saturating_add(samples.len())
            .saturating_sub(capacity);
        let discard = overflow.min(queue.len());
        queue.drain(..discard);
        queue.extend(samples.iter().copied());
    }
}

/// 再生キューから指定チャンネル数の出力スライスへPCMを書き込む。
fn write_audio(output: &mut [f32], channels: usize, queue: &Mutex<VecDeque<f32>>) {
    let Ok(mut queue) = queue.lock() else {
        output.fill(0.0);
        return;
    };
    for frame in output.chunks_mut(channels) {
        let left = queue.pop_front().unwrap_or(0.0);
        let right = queue.pop_front().unwrap_or(0.0);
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
