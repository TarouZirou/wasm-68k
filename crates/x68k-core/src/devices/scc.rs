//! Z8530 SCC（Channel A: RS-232Cシリアル／仮想モデム、Channel B: マウス）。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::modem::{ModemEvent, VirtualModem};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(crate) struct Scc {
    registers_a: [u8; 16],
    registers_b: [u8; 16],
    selected_a: Option<u8>,
    selected_b: Option<u8>,
    vector: u8,
    receive_a: VecDeque<u8>,
    receive_b: VecDeque<u8>,
    tx_a_irq_pending: bool,
    modem: VirtualModem,
    mouse_dx: i16,
    mouse_dy: i16,
    mouse_buttons: u8,
}

impl Scc {
    /// 対象のメモリまたはレジスタを読み取り、規定の読出し副作用を反映して値を返す。
    pub(crate) fn read(&mut self, offset: u32) -> u8 {
        match offset & 7 {
            // Channel B Control ($E98001)
            1 => {
                let reg = self.selected_b.take().unwrap_or(0);
                match reg {
                    0 => u8::from(!self.receive_b.is_empty()),
                    1 => 0x01,
                    2 => self.acknowledge(),
                    _ => 0,
                }
            }
            // Channel B Data ($E98003)
            3 => self.receive_b.pop_front().unwrap_or(0),
            // Channel A Control ($E98005)
            5 => {
                let reg = self.selected_a.take().unwrap_or(0);
                match reg {
                    0 => {
                        let rx_avail = u8::from(!self.receive_a.is_empty());
                        let dcd = if self.modem.carrier_detect() {
                            0x08
                        } else {
                            0x00
                        };
                        // bit 2 = TX Buffer Empty, bit 5 = CTS
                        rx_avail | 0x04 | dcd | 0x20
                    }
                    1 => 0x01, // All Sent
                    2 => self.vector,
                    3 => {
                        let mut ip = 0u8;
                        if !self.receive_a.is_empty() && (self.registers_a[1] & 0x18) != 0 {
                            ip |= 0x20; // Ch.A RX IP
                        }
                        if self.tx_a_irq_pending && (self.registers_a[1] & 0x02) != 0 {
                            ip |= 0x10; // Ch.A TX IP
                        }
                        if !self.receive_b.is_empty() {
                            ip |= 0x04; // Ch.B RX IP
                        }
                        ip
                    }
                    _ => 0,
                }
            }
            // Channel A Data ($E98007)
            7 => self.receive_a.pop_front().unwrap_or(0),
            _ => 0,
        }
    }

    /// 対象のメモリまたはレジスタへ値を書き込み、関連する副作用を反映する。
    pub(crate) fn write(&mut self, offset: u32, value: u8) {
        match offset & 7 {
            // Channel B Control ($E98001)
            1 => {
                if let Some(register) = self.selected_b.take() {
                    if register == 5
                        && self.registers_b[5] & 2 == 0
                        && value & 2 != 0
                        && self.registers_b[3] & 1 != 0
                        && self.receive_b.is_empty()
                    {
                        self.latch_mouse_packet();
                    }
                    if register == 2 {
                        self.vector = value;
                        self.registers_a[2] = value;
                    }
                    if register == 9 {
                        self.registers_a[9] = value;
                    }
                    self.registers_b[usize::from(register)] = value;
                } else if value & 0xf0 == 0 {
                    self.selected_b = Some(value & 0x0f);
                }
            }
            // Channel A Control ($E98005)
            5 => {
                if let Some(register) = self.selected_a.take() {
                    match register {
                        2 => {
                            self.registers_a[2] = value;
                            self.registers_b[2] = value;
                            self.vector = value;
                        }
                        9 => {
                            self.registers_a[9] = value;
                            self.registers_b[9] = value;
                            if value & 0xc0 == 0xc0 {
                                // Hardware reset
                                self.receive_a.clear();
                                self.tx_a_irq_pending = false;
                            }
                        }
                        _ => self.registers_a[usize::from(register)] = value,
                    }
                } else {
                    match value & 0x38 {
                        0x28 => self.tx_a_irq_pending = false, // Reset TX Int Pending
                        _ => {}
                    }
                    if value & 0x0f != 0 {
                        self.selected_a = Some(value & 0x0f);
                    }
                }
            }
            // Channel A Data ($E98007)
            7 => {
                self.modem.write_from_guest(value, &mut self.receive_a);
                if (self.registers_a[1] & 0x02) != 0 {
                    self.tx_a_irq_pending = true;
                }
            }
            _ => {}
        }
    }

    /// 仮想モデムの有効・無効を切り替える。
    pub(crate) fn set_modem_enabled(&mut self, enabled: bool) {
        self.modem.set_enabled(enabled);
    }

    /// 仮想モデムが有効かを返す。
    pub(crate) fn modem_enabled(&self) -> bool {
        self.modem.is_enabled()
    }

    /// 仮想モデムがオンライン接続中かを返す。
    pub(crate) fn modem_online(&self) -> bool {
        self.modem.is_online()
    }

    /// ホスト側ブリッジのキャリア状態（接続成功／切断）をモデムへ反映する。
    pub(crate) fn set_modem_carrier(&mut self, connected: bool) {
        self.modem.set_carrier(connected, &mut self.receive_a);
    }

    /// RS-232C (Ch.A) へホスト側から受信データを投入する。
    pub(crate) fn push_serial_rx(&mut self, bytes: &[u8]) {
        self.modem.push_from_host(bytes, &mut self.receive_a);
    }

    /// RS-232C (Ch.A) からホスト側へ送信されたデータを取り出す。
    pub(crate) fn drain_serial_tx(&mut self) -> Vec<u8> {
        self.modem.drain_host_tx()
    }

    /// 仮想モデムが発生させたダイヤル・切断イベントを取り出す。
    pub(crate) fn drain_modem_events(&mut self) -> Vec<ModemEvent> {
        self.modem.drain_events()
    }

    /// ホストの相対移動量をX68000マウスカウンタへ加算する。
    pub(crate) fn move_mouse(&mut self, dx: i16, dy: i16) {
        self.mouse_dx = self.mouse_dx.saturating_add(dx);
        self.mouse_dy = self.mouse_dy.saturating_add(dy);
    }

    /// 指定値を内部状態へ反映し、依存する設定や派生値も更新する。
    pub(crate) fn set_button(&mut self, button: u8, pressed: bool) {
        let mask = 1u8.checked_shl(u32::from(button.min(7))).unwrap_or(0);
        if pressed {
            self.mouse_buttons |= mask;
        } else {
            self.mouse_buttons &= !mask;
        }
    }

    /// SCCが保持する現在のX68000マウスボタンビットを返す。
    pub(crate) fn mouse_buttons(&self) -> u8 {
        // 診断JSON用。packetをlatchしなくてもfrontendの変換結果を検査できる。
        self.mouse_buttons
    }

    /// `interrupt_pending` の条件が現在成立しているかを、副作用なく判定して返す。
    pub(crate) fn interrupt_pending(&self) -> bool {
        if self.registers_b[9] & 0x08 == 0 {
            return false;
        }
        self.ch_a_rx_irq() || self.ch_a_tx_irq() || self.ch_b_rx_irq()
    }

    /// 割り込み状態を更新し、CPUと周辺機器のハンドシェイクを進める。
    pub(crate) fn acknowledge(&self) -> u8 {
        if self.registers_b[9] & 2 != 0 {
            return 0xff;
        }
        if self.registers_b[9] & 1 != 0 {
            // VIS (Vector Includes Status): Ch.A RX (0b110), Ch.A TX (0b100), Ch.B RX (0b010)
            let code = if self.ch_a_rx_irq() {
                0x06u8
            } else if self.ch_a_tx_irq() {
                0x04u8
            } else {
                0x02u8
            };
            if self.registers_b[9] & 0x10 != 0 {
                // Status High (bits 6:4)
                return (self.vector & 0x8f) | (code << 4);
            }
            // Status Low (bits 3:1)
            return (self.vector & 0xf1) | (code << 1);
        }
        self.vector
    }

    fn ch_a_rx_irq(&self) -> bool {
        let mode = self.registers_a[1] & 0x18;
        !self.receive_a.is_empty() && (mode == 0x10 || mode == 0x18 || mode == 0x08)
    }

    fn ch_a_tx_irq(&self) -> bool {
        self.tx_a_irq_pending && (self.registers_a[1] & 0x02) != 0
    }

    fn ch_b_rx_irq(&self) -> bool {
        let receive_mode = self.registers_b[1] & 0x18;
        (!self.receive_b.is_empty() && receive_mode == 0x10)
            || (self.receive_b.len() == 3 && receive_mode == 0x08)
    }

    /// 現在の移動量とボタン状態をSCCマウスパケットとしてラッチする。
    fn latch_mouse_packet(&mut self) {
        let dx = self.mouse_dx.clamp(-128, 127) as i8;
        let dy = self.mouse_dy.clamp(-128, 127) as i8;
        self.mouse_dx -= i16::from(dx);
        self.mouse_dy -= i16::from(dy);
        self.receive_b
            .extend([self.mouse_buttons, dx as u8, dy as u8]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// `rts_edge_latches_three_byte_mouse_packet` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn rts_edge_latches_three_byte_mouse_packet() {
        let mut scc = Scc::default();
        scc.write(1, 3);
        scc.write(1, 1);
        scc.move_mouse(12, -7);
        scc.set_button(0, true);
        scc.write(1, 5);
        scc.write(1, 2);
        assert_eq!(scc.read(1), 1);
        assert_eq!([scc.read(3), scc.read(3), scc.read(3)], [1, 12, 249]);
    }

    #[test]
    fn channel_a_rs232c_talks_to_virtual_modem_and_raises_irq() {
        let mut scc = Scc::default();
        scc.set_modem_enabled(true);
        // WR9 = MIE + VIS, WR2 = 0x50, Ch.A WR1 = RX interrupt enable
        scc.write(5, 9);
        scc.write(5, 0x09);
        scc.write(5, 2);
        scc.write(5, 0x50);
        scc.write(5, 1);
        scc.write(5, 0x10);

        for &b in b"AT\r" {
            scc.write(7, b);
        }
        assert!(scc.interrupt_pending());
        assert_eq!(scc.acknowledge(), 0x5c);

        let mut response = String::new();
        while scc.read(5) & 1 != 0 {
            response.push(char::from(scc.read(7)));
        }
        assert!(response.contains("OK"), "unexpected response: {response:?}");
    }
}
