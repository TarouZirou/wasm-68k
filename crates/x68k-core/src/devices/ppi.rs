//! uPD8255 PPI（ジョイスティック2ポート、サイバースティック／6ボタンパッド、ADPCM制御）。

use serde::{Deserialize, Serialize};

use crate::JoystickKind;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PortState {
    kind: JoystickKind,
    /// 標準2ボタン向けの生レジスタ値（active-low）。
    digital: u8,
    /// 拡張コントローラ向けボタン状態（bit 0..=7: A, B, C, D/X, E1/Y, E2/Z, Start, Select）。
    buttons: u16,
    /// アナログ軸（0=X, 1=Y, 2=Throttle/Z, 3=Aux、-32768..=32767）。
    axes: [i16; 4],
    /// 6ボタンパッド用THパルス回数。
    md6_phase: u8,
    /// サイバースティック用12ニブル送出バッファ。
    cyber_nibbles: [u8; 12],
    /// サイバースティックの現在の送出ステップ（0..=23、24以上でアイドル）。
    cyber_step: u8,
}

impl Default for PortState {
    fn default() -> Self {
        Self {
            kind: JoystickKind::Standard2Button,
            digital: 0xff,
            buttons: 0,
            axes: [0; 4],
            md6_phase: 0,
            cyber_nibbles: [0x0f; 12],
            cyber_step: 24,
        }
    }
}

impl PortState {
    /// 6ボタンパッドのTHライン状態に応じたポート読み出し値を合成する。
    fn read_md6(&self, th_high: bool) -> u8 {
        let up = self.axes[1] < -8_192;
        let down = self.axes[1] > 8_192;
        let left = self.axes[0] < -8_192;
        let right = self.axes[0] > 8_192;
        let btn = |idx: u8| (self.buttons & (1u16 << idx)) != 0;

        let mut value = 0xffu8;
        if th_high {
            if self.md6_phase == 3 {
                // 3回目TH=1: Z(0), Y(1), X(2), Mode(3), A(5), B(6)
                clear_if(&mut value, 0, btn(5));
                clear_if(&mut value, 1, btn(4));
                clear_if(&mut value, 2, btn(3));
                clear_if(&mut value, 3, btn(7));
            } else {
                clear_if(&mut value, 0, up);
                clear_if(&mut value, 1, down);
                clear_if(&mut value, 2, left);
                clear_if(&mut value, 3, right);
            }
            clear_if(&mut value, 5, btn(0)); // Trigger A
            clear_if(&mut value, 6, btn(1)); // Trigger B
        } else {
            // TH=0: Left/Rightを同時Low(0)にしてMDパッド検出に応答し、Start(5)/C(6)を返す
            clear_if(&mut value, 0, up);
            clear_if(&mut value, 1, down);
            value &= !(1 << 2);
            value &= !(1 << 3);
            clear_if(&mut value, 5, btn(6)); // Start
            clear_if(&mut value, 6, btn(2)); // C
        }
        value
    }

    /// サイバースティック(CZ-8NJ2)のREQ立下りで12ニブルのスナップショットをラッチする。
    fn latch_cyberstick(&mut self) {
        let btn = |idx: u8| (self.buttons & (1u16 << idx)) != 0;
        let pack_buttons = |b3: bool, b2: bool, b1: bool, b0: bool| -> u8 {
            let mut n = 0x0fu8;
            if b3 {
                n &= !0x08;
            }
            if b2 {
                n &= !0x04;
            }
            if b1 {
                n &= !0x02;
            }
            if b0 {
                n &= !0x01;
            }
            n
        };
        let to_u8 = |axis: i16| -> u8 { ((i32::from(axis) + 32_768) >> 8).clamp(0, 255) as u8 };
        let x = to_u8(self.axes[0]);
        let y = to_u8(self.axes[1]);
        let throttle = to_u8(self.axes[2]);
        let aux = to_u8(self.axes[3]);

        self.cyber_nibbles = [
            pack_buttons(btn(0), btn(1), btn(2), btn(3)), // A, B, C, D
            pack_buttons(btn(4), btn(5), btn(6), btn(7)), // E1, E2, Start, Select
            (y >> 4) & 0x0f,
            (x >> 4) & 0x0f,
            (throttle >> 4) & 0x0f,
            (aux >> 4) & 0x0f,
            y & 0x0f,
            x & 0x0f,
            throttle & 0x0f,
            aux & 0x0f,
            pack_buttons(btn(0), btn(1), btn(0), btn(1)),
            0x0f,
        ];
        self.cyber_step = 0;
    }

    /// サイバースティックの次のニブル／ハンドシェイク状態を読み出す。
    ///
    /// 各ニブルはACK=Low(データ確定)→ACK=High(遷移)の2フェーズで交互にL/H(bit 6)を反転する。
    fn read_cyberstick(&mut self) -> u8 {
        if self.cyber_step >= 24 {
            return 0xff;
        }
        let nibble_index = usize::from(self.cyber_step / 2);
        let ack_high = (self.cyber_step & 1) != 0;
        let lh_high = (nibble_index & 1) != 0;
        let data = self.cyber_nibbles[nibble_index] & 0x0f;
        self.cyber_step += 1;

        let mut value = 0x90u8 | data; // bit 7 & reserved bit 4 high
        if ack_high {
            value |= 0x20; // bit 5 = ACK
        }
        if lh_high {
            value |= 0x40; // bit 6 = L/H
        }
        value
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Ppi {
    ports: [PortState; 2],
    port_c: u8,
    control: u8,
}

impl Default for Ppi {
    /// ハードウェアのリセット直後に相当する既定状態を構築して返す。
    fn default() -> Self {
        Self {
            ports: [PortState::default(), PortState::default()],
            port_c: 0x0b,
            control: 0,
        }
    }
}

impl Ppi {
    /// 対象のメモリまたはレジスタを読み取り、規定の読出し副作用を反映して値を返す。
    pub(crate) fn read(&mut self, offset: u32) -> u8 {
        match offset & 7 {
            1 => self.read_port(0),
            3 => self.read_port(1),
            5 => self.port_c,
            7 => self.control,
            _ => 0xff,
        }
    }

    /// 対象のメモリまたはレジスタへ値を書き込み、関連する副作用を反映する。
    pub(crate) fn write(&mut self, offset: u32, value: u8) {
        match offset & 7 {
            1 => self.ports[0].digital = value,
            3 => self.ports[1].digital = value,
            5 => self.update_port_c(value),
            7 if value & 0x80 == 0 => {
                let mask = 1 << ((value >> 1) & 7);
                let next = if value & 1 != 0 {
                    self.port_c | mask
                } else {
                    self.port_c & !mask
                };
                self.update_port_c(next);
            }
            7 => self.control = value,
            _ => {}
        }
    }

    /// 指定ポートのコントローラ種別（標準2ボタン / 6ボタン / サイバースティック）を設定する。
    pub(crate) fn set_joystick_kind(&mut self, port: u8, kind: JoystickKind) {
        let port = usize::from(port.min(1));
        self.ports[port].kind = kind;
        self.ports[port].md6_phase = 0;
        self.ports[port].cyber_step = 24;
    }

    /// 指定ポートのコントローラ種別を返す。
    pub(crate) fn joystick_kind(&self, port: u8) -> JoystickKind {
        self.ports[usize::from(port.min(1))].kind
    }

    /// 指定値を内部状態へ反映し、依存する設定や派生値も更新する。
    pub(crate) fn set_button(&mut self, port: u8, button: u8, pressed: bool) {
        let port = usize::from(port.min(1));
        if button < 16 {
            let mask = 1u16 << button;
            if pressed {
                self.ports[port].buttons |= mask;
            } else {
                self.ports[port].buttons &= !mask;
            }
        }
        // PPI read値のbit 4は常時highの予約線で、trigger A/Bはbit 5/6。
        // 標準2button joystickに無い追加buttonは同じ線へaliasせず無視する。
        let Some(bit) = (button < 2).then_some(5 + button) else {
            return;
        };
        self.set_active_low(port, bit, pressed);
    }

    /// 指定値を内部状態へ反映し、依存する設定や派生値も更新する。
    pub(crate) fn set_axis(&mut self, port: u8, axis: u8, value: i16) {
        let port = usize::from(port.min(1));
        if (axis as usize) < self.ports[port].axes.len() {
            self.ports[port].axes[usize::from(axis)] = value;
        }
        if axis < 2 {
            let (negative, positive) = if axis & 1 == 0 { (2, 3) } else { (0, 1) };
            self.set_active_low(port, negative, value < -8_192);
            self.set_active_low(port, positive, value > 8_192);
        }
    }

    /// 現在のレジスタ値または入力から `port_c` に対応する描画・転送情報を算出して返す。
    pub(crate) fn port_c(&self) -> u8 {
        self.port_c
    }

    /// 指定ポートの読み出し値をコントローラ種別に応じて返す。
    fn read_port(&mut self, port: usize) -> u8 {
        let strobe_high = (self.port_c & (1 << (4 + port))) != 0;
        match self.ports[port].kind {
            JoystickKind::Standard2Button => self.ports[port].digital,
            JoystickKind::MegaDrive6Button => self.ports[port].read_md6(strobe_high),
            JoystickKind::CyberStickAnalog => self.ports[port].read_cyberstick(),
        }
    }

    /// Port Cの更新に伴うストローブ／REQエッジ（bit 4: Port 0, bit 5: Port 1）を検出する。
    fn update_port_c(&mut self, next: u8) {
        let previous = self.port_c;
        self.port_c = next;
        for port in 0..2 {
            let mask = 1u8 << (4 + port);
            let was_high = (previous & mask) != 0;
            let is_high = (next & mask) != 0;
            match self.ports[port].kind {
                JoystickKind::Standard2Button => {}
                JoystickKind::MegaDrive6Button => {
                    if was_high && !is_high {
                        self.ports[port].md6_phase = (self.ports[port].md6_phase + 1) & 3;
                    }
                }
                JoystickKind::CyberStickAnalog => {
                    if was_high && !is_high {
                        self.ports[port].latch_cyberstick();
                    }
                }
            }
        }
    }

    /// 指定値を内部状態へ反映し、依存する設定や派生値も更新する。
    fn set_active_low(&mut self, port: usize, bit: u8, active: bool) {
        let mask = 1 << bit;
        if active {
            self.ports[port].digital &= !mask;
        } else {
            self.ports[port].digital |= mask;
        }
    }
}

fn clear_if(value: &mut u8, bit: u8, active: bool) {
    if active {
        *value &= !(1 << bit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// `joystick_is_active_low_and_axis_has_dead_zone` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn joystick_is_active_low_and_axis_has_dead_zone() {
        let mut ppi = Ppi::default();
        ppi.set_axis(0, 0, -20_000);
        ppi.set_button(0, 0, true);
        assert_eq!(ppi.read(1) & 0x24, 0);
        ppi.set_axis(0, 0, 0);
        ppi.set_button(0, 0, false);
        assert_eq!(ppi.read(1) & 0x2c, 0x2c);
    }

    #[test]
    /// button 0/1が予約bit 4ではなくtrigger A/Bへactive-lowで入ることを検証する。
    fn joystick_buttons_use_trigger_a_and_b_bits() {
        let mut ppi = Ppi::default();
        ppi.set_button(0, 0, true);
        ppi.set_button(0, 1, true);
        assert_eq!(ppi.read(1) & 0x70, 0x10);
        ppi.set_button(0, 2, false);
        assert_eq!(ppi.read(1) & 0x70, 0x10);
        ppi.set_button(0, 0, false);
        ppi.set_button(0, 1, false);
        assert_eq!(ppi.read(1) & 0x70, 0x70);
    }

    #[test]
    fn cyberstick_emits_12_nibble_analog_packet_on_req_edge() {
        let mut ppi = Ppi::default();
        ppi.set_joystick_kind(0, JoystickKind::CyberStickAnalog);
        ppi.set_button(0, 0, true); // A
        ppi.set_button(0, 2, true); // C
        ppi.set_axis(0, 0, 32_767); // X = 0xff
        ppi.set_axis(0, 1, -32_768); // Y = 0x00
        ppi.set_axis(0, 2, 0); // Throttle = 0x80

        // Port C bit 4: 1 -> 0 でREQ立下り
        ppi.write(5, 0x10);
        ppi.write(5, 0x00);

        let mut nibbles = [0u8; 12];
        for (i, slot) in nibbles.iter_mut().enumerate() {
            let low_ack = ppi.read(1);
            assert_eq!(low_ack & 0x20, 0, "ACK must be low on valid phase {i}");
            assert_eq!(
                (low_ack & 0x40) != 0,
                (i & 1) != 0,
                "LH must toggle per nibble"
            );
            *slot = low_ack & 0x0f;
            let high_ack = ppi.read(1);
            assert_ne!(high_ack & 0x20, 0, "ACK must return high");
        }

        // Nibble 0: A(bit3)=0, B(bit2)=1, C(bit1)=0, D(bit0)=1 -> 0b0101
        assert_eq!(nibbles[0], 0b0101);
        let y = (nibbles[2] << 4) | nibbles[6];
        let x = (nibbles[3] << 4) | nibbles[7];
        let throttle = (nibbles[4] << 4) | nibbles[8];
        assert_eq!(y, 0x00);
        assert_eq!(x, 0xff);
        assert_eq!(throttle, 0x80);
        assert_eq!(nibbles[11], 0x0f);
    }

    #[test]
    fn six_button_pad_multiplexes_start_c_and_xyz_via_th_line() {
        let mut ppi = Ppi::default();
        ppi.set_joystick_kind(0, JoystickKind::MegaDrive6Button);
        ppi.set_button(0, 2, true); // C
        ppi.set_button(0, 3, true); // X
        ppi.set_button(0, 6, true); // Start

        // TH=0 で Left/Right=0, Start(bit5)=0, C(bit6)=0
        ppi.write(5, 0x10);
        ppi.write(5, 0x00);
        let th_low = ppi.read(1);
        assert_eq!(th_low & 0x6c, 0);

        // 3回目のTH立下り後のTH=1で X(bit2)=0 が返る
        for _ in 0..2 {
            ppi.write(5, 0x10);
            ppi.write(5, 0x00);
        }
        ppi.write(5, 0x10);
        assert_eq!(ppi.read(1) & 0x04, 0);
    }
}
