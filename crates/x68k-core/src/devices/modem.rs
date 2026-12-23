//! RS-232C接続の仮想Hayes ATコマンドモデム（パソコン通信・PPP/SLIP・WebSocket中継用）。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

const MAX_SERIAL_QUEUE: usize = 65_536;
const MAX_COMMAND_LEN: usize = 256;

/// ホスト（WebSocketブリッジ／ネイティブTCP等）へ通知するモデム制御イベント。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModemEvent {
    /// `ATDT`/`ATDP` で指定された宛先への接続要求。
    Dial(String),
    /// `ATH` または DTR 断による切断通知。
    Hangup,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum ModemMode {
    Command,
    LocalEcho,
    Online,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct VirtualModem {
    enabled: bool,
    mode: ModemMode,
    echo: bool,
    quiet: bool,
    verbose: bool,
    carrier: bool,
    command_line: Vec<u8>,
    plus_count: u8,
    #[serde(skip, default)]
    host_tx: VecDeque<u8>,
    #[serde(skip, default)]
    events: Vec<ModemEvent>,
}

impl Default for VirtualModem {
    /// ハードウェアのリセット直後に相当する既定状態を構築して返す。
    fn default() -> Self {
        Self {
            enabled: false,
            mode: ModemMode::Command,
            echo: true,
            quiet: false,
            verbose: true,
            carrier: false,
            command_line: Vec::new(),
            plus_count: 0,
            host_tx: VecDeque::new(),
            events: Vec::new(),
        }
    }
}

impl VirtualModem {
    /// 仮想モデムの接続有無を切り替える。
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if !enabled {
            self.hangup();
        }
    }

    /// 仮想モデムが接続されているかを返す。
    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// キャリア（DCD）が確立しているかを返す。
    #[inline]
    pub(crate) fn carrier_detect(&self) -> bool {
        self.enabled && self.carrier
    }

    /// オンラインデータ転送中かを返す。
    #[inline]
    pub(crate) fn is_online(&self) -> bool {
        self.enabled && self.mode != ModemMode::Command
    }

    /// 状態を工場出荷時へリセットする。
    pub(crate) fn reset(&mut self) {
        self.mode = ModemMode::Command;
        self.echo = true;
        self.quiet = false;
        self.verbose = true;
        self.carrier = false;
        self.command_line.clear();
        self.plus_count = 0;
    }

    /// ホスト側ブリッジの接続結果（キャリア確立・切断）を反映する。
    pub(crate) fn set_carrier(&mut self, connected: bool, rx_to_guest: &mut VecDeque<u8>) {
        if !self.enabled {
            return;
        }
        if connected {
            self.carrier = true;
            self.mode = ModemMode::Online;
            self.plus_count = 0;
            self.respond(rx_to_guest, "CONNECT 38400", "1");
        } else {
            let was_connected = self.carrier || self.mode != ModemMode::Command;
            self.carrier = false;
            self.mode = ModemMode::Command;
            self.plus_count = 0;
            if was_connected {
                self.respond(rx_to_guest, "NO CARRIER", "3");
            }
        }
    }

    /// X68000（SCC Ch.A TX）から送信された1バイトを処理する。
    pub(crate) fn write_from_guest(&mut self, byte: u8, rx_to_guest: &mut VecDeque<u8>) {
        if !self.enabled {
            self.push_host_tx(byte);
            return;
        }
        match self.mode {
            ModemMode::Command => self.handle_command_byte(byte, rx_to_guest),
            ModemMode::LocalEcho => {
                if self.check_escape(byte, rx_to_guest) {
                    return;
                }
                push_bounded(rx_to_guest, byte);
                if byte == b'\r' {
                    push_bounded(rx_to_guest, b'\n');
                }
            }
            ModemMode::Online => {
                if self.check_escape(byte, rx_to_guest) {
                    return;
                }
                self.push_host_tx(byte);
            }
        }
    }

    /// ホスト側ブリッジから受信したバイト列をX68000（SCC Ch.A RX）へ投入する。
    pub(crate) fn push_from_host(&mut self, bytes: &[u8], rx_to_guest: &mut VecDeque<u8>) {
        for &byte in bytes {
            push_bounded(rx_to_guest, byte);
        }
    }

    /// ホスト側ブリッジへ渡す送信済みバイト列を取り出す。
    pub(crate) fn drain_host_tx(&mut self) -> Vec<u8> {
        self.host_tx.drain(..).collect()
    }

    /// 未処理のダイヤル・切断イベントを取り出す。
    pub(crate) fn drain_events(&mut self) -> Vec<ModemEvent> {
        std::mem::take(&mut self.events)
    }

    /// オンライン中に `+++` エスケープ列を受信したらコマンドモードへ戻る。
    fn check_escape(&mut self, byte: u8, rx_to_guest: &mut VecDeque<u8>) -> bool {
        if byte == b'+' {
            self.plus_count = self.plus_count.saturating_add(1);
            if self.plus_count == 3 {
                self.plus_count = 0;
                self.mode = ModemMode::Command;
                self.respond(rx_to_guest, "OK", "0");
                return true;
            }
            return false;
        }
        self.plus_count = 0;
        false
    }

    /// コマンドモードで1文字を受け取り、改行でATコマンドを実行する。
    fn handle_command_byte(&mut self, byte: u8, rx_to_guest: &mut VecDeque<u8>) {
        if byte == b'\n' {
            return;
        }
        if byte == 0x08 || byte == 0x7f {
            if self.command_line.pop().is_some() && self.echo {
                push_slice(rx_to_guest, b"\x08 \x08");
            }
            return;
        }
        if self.echo {
            push_bounded(rx_to_guest, byte);
        }
        if byte == b'\r' {
            if self.echo {
                push_bounded(rx_to_guest, b'\n');
            }
            let line = std::mem::take(&mut self.command_line);
            self.execute_command(&line, rx_to_guest);
        } else if self.command_line.len() < MAX_COMMAND_LEN {
            self.command_line.push(byte);
        }
    }

    /// 1行のATコマンドを解釈して実行する。
    fn execute_command(&mut self, raw: &[u8], rx_to_guest: &mut VecDeque<u8>) {
        let text = String::from_utf8_lossy(raw);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        let upper = trimmed.to_ascii_uppercase();
        if !upper.starts_with("AT") {
            self.respond(rx_to_guest, "ERROR", "4");
            return;
        }
        let args = trimmed[2..].trim();
        let args_upper = upper[2..].trim();

        if args_upper.is_empty() {
            self.respond(rx_to_guest, "OK", "0");
            return;
        }
        if let Some(target) = strip_dial_prefix(args, args_upper) {
            self.dial(target, rx_to_guest);
            return;
        }

        let mut chars = args_upper.as_bytes();
        while !chars.is_empty() {
            match chars[0] {
                b' ' | b';' => chars = &chars[1..],
                b'Z' => {
                    self.reset();
                    chars = consume_digits(&chars[1..]);
                }
                b'E' => {
                    let (val, rest) = take_digit(&chars[1..], 0);
                    self.echo = val != 0;
                    chars = rest;
                }
                b'Q' => {
                    let (val, rest) = take_digit(&chars[1..], 0);
                    self.quiet = val != 0;
                    chars = rest;
                }
                b'V' => {
                    let (val, rest) = take_digit(&chars[1..], 1);
                    self.verbose = val != 0;
                    chars = rest;
                }
                b'H' => {
                    let (_, rest) = take_digit(&chars[1..], 0);
                    self.hangup();
                    chars = rest;
                }
                b'O' => {
                    let (_, _rest) = take_digit(&chars[1..], 0);
                    if self.carrier {
                        self.mode = ModemMode::Online;
                        self.respond(rx_to_guest, "CONNECT 38400", "1");
                    } else {
                        self.respond(rx_to_guest, "NO CARRIER", "3");
                    }
                    return;
                }
                b'I' => {
                    let (_, rest) = take_digit(&chars[1..], 0);
                    push_slice(rx_to_guest, b"\r\nwasm-68k Virtual Hayes Modem 38400\r\n");
                    chars = rest;
                }
                b'S' | b'&' | b'M' | b'L' | b'X' | b'N' | b'\\' | b'%' => {
                    // 互換性のため一般的なSレジスタ・拡張設定コマンドを受理する。
                    chars = consume_param(&chars[1..]);
                }
                _ => {
                    self.respond(rx_to_guest, "ERROR", "4");
                    return;
                }
            }
        }
        self.respond(rx_to_guest, "OK", "0");
    }

    /// `ATDT` / `ATDP` / `ATD` のダイヤル要求を処理する。
    fn dial(&mut self, target: &str, rx_to_guest: &mut VecDeque<u8>) {
        let lower = target.to_ascii_lowercase();
        if lower == "echo" || lower == "loopback" {
            self.carrier = true;
            self.mode = ModemMode::LocalEcho;
            self.respond(rx_to_guest, "CONNECT 38400", "1");
            return;
        }
        if lower == "bbs" || lower == "info" {
            self.carrier = true;
            self.mode = ModemMode::LocalEcho;
            self.respond(rx_to_guest, "CONNECT 38400", "1");
            push_slice(
                rx_to_guest,
                b"\r\n*** wasm-68k X68000 Virtual BBS ***\r\nLocal echo ready. Send +++ to return to AT command mode.\r\n",
            );
            return;
        }
        if target.is_empty() {
            self.respond(rx_to_guest, "ERROR", "4");
            return;
        }
        self.events.push(ModemEvent::Dial(target.to_string()));
    }

    /// 回線を切断し、コマンドモードへ戻す。
    fn hangup(&mut self) {
        if self.carrier || self.mode != ModemMode::Command {
            self.events.push(ModemEvent::Hangup);
        }
        self.carrier = false;
        self.mode = ModemMode::Command;
        self.plus_count = 0;
    }

    /// 結果コード（verbose または numeric）をゲストRXへ書き込む。
    fn respond(&self, rx_to_guest: &mut VecDeque<u8>, verbose: &str, numeric: &str) {
        if self.quiet {
            return;
        }
        if self.verbose {
            push_slice(rx_to_guest, b"\r\n");
            push_slice(rx_to_guest, verbose.as_bytes());
            push_slice(rx_to_guest, b"\r\n");
        } else {
            push_slice(rx_to_guest, numeric.as_bytes());
            push_slice(rx_to_guest, b"\r");
        }
    }

    /// ホスト向けTXキューへ上限付きで1バイト追加する。
    fn push_host_tx(&mut self, byte: u8) {
        push_bounded(&mut self.host_tx, byte);
    }
}

/// `DT`/`DP`/`D` プレフィックスを剥がしてダイヤル先文字列を返す。
fn strip_dial_prefix<'a>(raw: &'a str, upper: &str) -> Option<&'a str> {
    if upper.starts_with("DT") || upper.starts_with("DP") {
        Some(raw[2..].trim())
    } else if upper.starts_with('D') {
        Some(raw[1..].trim())
    } else {
        None
    }
}

fn take_digit(bytes: &[u8], default: u8) -> (u8, &[u8]) {
    if let Some(&first) = bytes.first()
        && first.is_ascii_digit()
    {
        return (first - b'0', &bytes[1..]);
    }
    (default, bytes)
}

fn consume_digits(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first.is_ascii_digit() {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    bytes
}

fn consume_param(mut bytes: &[u8]) -> &[u8] {
    while let Some(&first) = bytes.first() {
        if first.is_ascii_alphanumeric() || first == b'=' || first == b'?' {
            bytes = &bytes[1..];
        } else {
            break;
        }
    }
    bytes
}

fn push_bounded(queue: &mut VecDeque<u8>, byte: u8) {
    if queue.len() >= MAX_SERIAL_QUEUE {
        queue.pop_front();
    }
    queue.push_back(byte);
}

fn push_slice(queue: &mut VecDeque<u8>, bytes: &[u8]) {
    for &byte in bytes {
        push_bounded(queue, byte);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn send(modem: &mut VirtualModem, text: &[u8], rx: &mut VecDeque<u8>) {
        for &b in text {
            modem.write_from_guest(b, rx);
        }
    }

    #[test]
    fn at_commands_dial_and_escape_sequence_work() {
        let mut modem = VirtualModem::default();
        modem.set_enabled(true);
        let mut rx = VecDeque::new();

        send(&mut modem, b"ATE0\r", &mut rx);
        let out: String = rx.drain(..).map(char::from).collect();
        assert!(out.contains("OK"));

        send(&mut modem, b"ATDT bbs\r", &mut rx);
        let banner: String = rx.drain(..).map(char::from).collect();
        assert!(banner.contains("CONNECT 38400"));
        assert!(banner.contains("Virtual BBS"));
        assert!(modem.carrier_detect());

        send(&mut modem, b"+++", &mut rx);
        let esc: String = rx.drain(..).map(char::from).collect();
        assert!(esc.contains("OK"));
        assert!(!modem.is_online());

        send(&mut modem, b"ATH\r", &mut rx);
        assert!(!modem.carrier_detect());
    }

    #[test]
    fn remote_dial_emits_host_event_and_bridges_data() {
        let mut modem = VirtualModem::default();
        modem.set_enabled(true);
        let mut rx = VecDeque::new();

        send(&mut modem, b"ATDT wss://bbs.example/ws\r", &mut rx);
        assert_eq!(
            modem.drain_events(),
            vec![ModemEvent::Dial("wss://bbs.example/ws".to_string())]
        );

        modem.set_carrier(true, &mut rx);
        assert!(modem.is_online());
        rx.clear();

        send(&mut modem, b"hello", &mut rx);
        assert_eq!(modem.drain_host_tx(), b"hello");

        modem.push_from_host(b"world", &mut rx);
        let recv: Vec<u8> = rx.drain(..).collect();
        assert_eq!(recv, b"world");
    }
}
