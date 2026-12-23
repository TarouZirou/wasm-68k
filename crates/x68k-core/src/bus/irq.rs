//! X68000バスの割り込み優先度調停とIOCエッジラッチ制御。

use crate::devices::neptune::{NEPTUNE_IRQ_LEVEL, NEPTUNE_IRQ_VECTOR};

use super::Bus;

impl Bus {
    /// キャッシュを利用して最優先割り込みレベルを返す。IOアクセスやtickで無効化される。
    #[inline]
    pub fn pending_irq_cached(&mut self) -> u8 {
        if !self.irq_dirty {
            return self.cached_irq;
        }
        self.pending_irq()
    }

    /// 現在CPUへ通知可能な最優先割り込みレベルを返す。
    pub fn pending_irq(&mut self) -> u8 {
        self.refresh_ioc_requests();
        let mfp = if self.devices.mfp.has_interrupt() {
            6
        } else {
            0
        };
        let scc = if self.devices.scc.interrupt_pending() {
            5
        } else {
            0
        };
        let midi = if self.devices.midi.interrupt_pending() {
            4
        } else {
            0
        };
        let dma = if self.devices.dma.interrupt_pending() {
            3
        } else {
            0
        };
        let neptune = if self.devices.neptune.interrupt_pending() {
            NEPTUNE_IRQ_LEVEL
        } else {
            0
        };
        let ioc = if self.devices.ioc_request & 0x0e != 0 {
            1
        } else {
            0
        };
        let level = self
            .devices
            .irq_level
            .max(mfp)
            .max(scc)
            .max(midi)
            .max(dma)
            .max(neptune)
            .max(ioc);
        self.cached_irq = level;
        self.irq_dirty = false;
        level
    }

    /// FDCとHDDの現在の要求線からIOC入力信号のアクティブ状態を返す。
    pub(super) fn live_ioc_signal(&self) -> u8 {
        (if self.devices.fdc.interrupt_pending() {
            0x80
        } else {
            0
        }) | (if self.devices.fdc.media_interrupt_pending() {
            0x40
        } else {
            0
        }) | (if self.devices.hdc.interrupt_pending() {
            0x10
        } else {
            0
        })
    }

    /// 現在の状態を調べ、次の処理時点または利用可能な結果を返す。
    pub(super) fn requests_for_signal(signal: u8, enable: u8) -> u8 {
        (if signal & 0x80 != 0 && enable & 0x04 != 0 {
            0x04
        } else {
            0
        }) | (if signal & 0x40 != 0 && enable & 0x02 != 0 {
            0x02
        } else {
            0
        }) | (if signal & 0x10 != 0 && enable & 0x08 != 0 {
            0x08
        } else {
            0
        })
    }

    /// IOCはデバイスのIRQ levelをMPUへ直結せず、0→1 edgeを要求として保持する。
    /// CPU acknowledgeで要求だけが消え、デバイス信号が一度下がるまでは再要求しない。
    pub(super) fn refresh_ioc_requests(&mut self) {
        let signal = self.live_ioc_signal();
        let rising = signal & !self.devices.ioc_signal;
        self.devices.ioc_request |= Self::requests_for_signal(rising, self.devices.ioc[1] & 0x0f);
        self.devices.ioc_signal = signal;
    }

    /// IOCの割り込み許可と接続デバイスの要求線からステータスレジスタ値を合成する。
    pub(super) fn ioc_status(&self) -> u8 {
        // bit 5はプリンタreadyとして常時1。low nibbleは割り込みenable。
        self.live_ioc_signal() | 0x20 | (self.devices.ioc[1] & 0x0f)
    }

    /// CPUの割り込み応答を最優先デバイスへ配送し、返されたベクタ番号を返す。
    pub(super) fn acknowledge_irq(&mut self, level: u8) -> u32 {
        self.irq_dirty = true;
        if level == 6
            && let Some(vector) = self.devices.mfp.acknowledge()
        {
            return u32::from(vector);
        }
        if level == 5 && self.devices.scc.interrupt_pending() {
            return u32::from(self.devices.scc.acknowledge());
        }
        if level == 4 && self.devices.midi.interrupt_pending() {
            return u32::from(self.devices.midi.acknowledge());
        }
        if level == 3
            && let Some(vector) = self.devices.dma.acknowledge()
        {
            return u32::from(vector);
        }
        if level == NEPTUNE_IRQ_LEVEL && self.devices.neptune.interrupt_pending() {
            return u32::from(NEPTUNE_IRQ_VECTOR);
        }
        if level == 1 {
            self.refresh_ioc_requests();
            if self.devices.ioc_request & 0x04 != 0 {
                self.devices.ioc_request &= !0x04;
                self.devices.ioc_ack_count = self.devices.ioc_ack_count.wrapping_add(1);
                return u32::from(self.devices.ioc[3]);
            }
            if self.devices.ioc_request & 0x02 != 0 {
                self.devices.ioc_request &= !0x02;
                self.devices.ioc_ack_count = self.devices.ioc_ack_count.wrapping_add(1);
                self.devices.fdc.acknowledge_media();
                return u32::from(self.devices.ioc[3] | 1);
            }
            if self.devices.ioc_request & 0x08 != 0 {
                self.devices.ioc_request &= !0x08;
                self.devices.ioc_ack_count = self.devices.ioc_ack_count.wrapping_add(1);
                self.devices.hdc.acknowledge();
                return u32::from(self.devices.ioc[3] | 2);
            }
        }
        if level == self.devices.irq_level {
            self.devices.irq_level = 0;
        }
        if level == 1 {
            self.devices.ioc_spurious_ack_count =
                self.devices.ioc_spurious_ack_count.wrapping_add(1);
            0x18
        } else {
            u32::from(self.devices.irq_vector)
        }
    }
}
