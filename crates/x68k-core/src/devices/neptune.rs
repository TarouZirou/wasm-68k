//! Neptune-X（NE2000 / DP8390互換 Ethernet 拡張ボード、$ECE000–$ECE3FF）。
//!
//! X68000の代表的なLAN拡張ボードであるNeptune-Xをエミュレートする。
//! NE2000のISA I/Oポート `0x300–0x31F` が `$ECE200–$ECE23F` へマップされ、
//! 奇数バイトでD0–D7、偶数バイトで16bit Remote DMA時のD8–D15へアクセスする。
//! 割り込みはX68000拡張バス IRQ2 / ベクタ `0xF9` を使用する。

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::virtual_net;

/// Neptune-Xの標準割り込みレベル（拡張バスIRQ2）。
pub(crate) const NEPTUNE_IRQ_LEVEL: u8 = 2;
/// Neptune-Xの標準割り込みベクタ（NetBSD/x68k・Human68kドライバ既定値）。
pub(crate) const NEPTUNE_IRQ_VECTOR: u8 = 0xf9;

const LOCAL_RAM_BASE: usize = 0x4000;
const LOCAL_RAM_SIZE: usize = 0x4000; // 16 KiB ($4000..$8000)
const PROM_SIZE: usize = 32;
const MAX_QUEUED_FRAMES: usize = 64;
const MIN_ETHERNET_FRAME: usize = 60;
const MAX_ETHERNET_FRAME: usize = 1518;

const CR_STP: u8 = 0x01;
const CR_STA: u8 = 0x02;
const CR_TXP: u8 = 0x04;

const ISR_PRX: u8 = 0x01;
const ISR_PTX: u8 = 0x02;
const ISR_OVW: u8 = 0x10;
const ISR_RDC: u8 = 0x40;
const ISR_RST: u8 = 0x80;

const DCR_WTS: u8 = 0x01;
const DCR_BOS: u8 = 0x02;

const RCR_AB: u8 = 0x04;
const RCR_AM: u8 = 0x08;
const RCR_PRO: u8 = 0x10;

/// 既定のステーションMACアドレス（ローカル管理ユニキャスト）。
pub(crate) const DEFAULT_MAC: [u8; 6] = [0x52, 0x54, 0x00, 0x68, 0x00, 0x01];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct NeptuneX {
    enabled: bool,
    virtual_gateway: bool,
    mac: [u8; 6],
    cr: u8,
    pstart: u8,
    pstop: u8,
    bnry: u8,
    tpsr: u8,
    tbcr: u16,
    isr: u8,
    rsar: u16,
    rbcr: u16,
    rcr: u8,
    tcr: u8,
    dcr: u8,
    imr: u8,
    tsr: u8,
    rsr: u8,
    par: [u8; 6],
    curr: u8,
    mar: [u8; 8],
    dma_read_latch: Option<u8>,
    dma_write_hi: Option<u8>,
    ram: Vec<u8>,
    #[serde(skip, default)]
    tx_queue: VecDeque<Vec<u8>>,
    tx_packets: u64,
    rx_packets: u64,
}

impl Default for NeptuneX {
    /// ハードウェアのリセット直後に相当する既定状態を構築して返す。
    fn default() -> Self {
        let mut nic = Self {
            enabled: false,
            virtual_gateway: true,
            mac: DEFAULT_MAC,
            cr: CR_STP | 0x20,
            pstart: 0x46,
            pstop: 0x80,
            bnry: 0x46,
            tpsr: 0x40,
            tbcr: 0,
            isr: ISR_RST,
            rsar: 0,
            rbcr: 0,
            rcr: 0,
            tcr: 0,
            dcr: 0,
            imr: 0,
            tsr: 0,
            rsr: 0,
            par: DEFAULT_MAC,
            curr: 0x47,
            mar: [0; 8],
            dma_read_latch: None,
            dma_write_hi: None,
            ram: vec![0; LOCAL_RAM_SIZE],
            tx_queue: VecDeque::new(),
            tx_packets: 0,
            rx_packets: 0,
        };
        nic.reset();
        nic
    }
}

impl NeptuneX {
    /// ボード装着状態を切り替える。
    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled {
            self.reset();
        }
    }

    /// ボードが装着されているかを返す。
    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// 組み込み仮想ゲートウェイ（ARP/ICMP Ping/DHCP）の有効・無効を切り替える。
    pub(crate) fn set_virtual_gateway(&mut self, enabled: bool) {
        self.virtual_gateway = enabled;
    }

    /// 組み込み仮想ゲートウェイが有効かを返す。
    pub(crate) fn virtual_gateway_enabled(&self) -> bool {
        self.virtual_gateway
    }

    /// ステーションMACアドレスを設定する。
    pub(crate) fn set_mac(&mut self, mac: [u8; 6]) {
        self.mac = mac;
        self.par = mac;
    }

    /// 現在のステーションMACアドレスを返す。
    pub(crate) fn mac(&self) -> [u8; 6] {
        self.mac
    }

    /// 送信・受信パケット累計数を診断用に返す。
    pub(crate) fn diagnostics(&self) -> (bool, bool, [u8; 6], u64, u64) {
        (
            self.enabled,
            self.virtual_gateway,
            self.mac,
            self.tx_packets,
            self.rx_packets,
        )
    }

    /// DP8390コアをリセット状態へ戻す。
    pub(crate) fn reset(&mut self) {
        self.cr = CR_STP | 0x20;
        self.isr = ISR_RST;
        self.imr = 0;
        self.tsr = 0;
        self.rsr = 0;
        self.rbcr = 0;
        self.dma_read_latch = None;
        self.dma_write_hi = None;
    }

    /// 割り込み要求が有効になっているかを返す。
    #[inline]
    pub(crate) fn interrupt_pending(&self) -> bool {
        self.enabled && ((self.isr & self.imr & 0x7f) != 0)
    }

    /// ホスト側ブリッジへ渡す送信済みEthernetフレームを取り出す。
    pub(crate) fn drain_tx(&mut self) -> Vec<Vec<u8>> {
        self.tx_queue.drain(..).collect()
    }

    /// 外部（WebSocketブリッジまたは仮想ゲートウェイ）からのEthernetフレームを受信リングへ格納する。
    pub(crate) fn receive_frame(&mut self, frame: &[u8]) -> bool {
        if !self.enabled || (self.cr & CR_STP) != 0 || (self.cr & CR_STA) == 0 {
            return false;
        }
        if frame.len() < 14 || frame.len() > MAX_ETHERNET_FRAME {
            return false;
        }
        let Some(is_multicast) = self.matches_receive_filter(frame) else {
            return false;
        };
        if self.pstart < 0x40 || self.pstop > 0x80 || self.pstart >= self.pstop {
            return false;
        }

        let payload_len = frame.len().max(MIN_ETHERNET_FRAME);
        let mut wire = Vec::with_capacity(payload_len + 4);
        wire.extend_from_slice(frame);
        wire.resize(payload_len, 0);
        let fcs = crc32fast::hash(&wire);
        wire.extend_from_slice(&fcs.to_le_bytes());

        let total_len = 4 + wire.len();
        let pages_needed = total_len.div_ceil(256);
        let ring_pages = usize::from(self.pstop - self.pstart);
        let free_pages = self.free_ring_pages();
        if pages_needed >= ring_pages || pages_needed > free_pages {
            self.isr |= ISR_OVW;
            return false;
        }

        let start_page = self.curr.clamp(self.pstart, self.pstop - 1);
        let mut next_page = start_page as usize + pages_needed;
        if next_page >= usize::from(self.pstop) {
            next_page = usize::from(self.pstart) + (next_page - usize::from(self.pstop));
        }

        let rsr = 0x01 | if is_multicast { 0x20 } else { 0x00 };
        let header = [
            rsr,
            next_page as u8,
            (total_len & 0xff) as u8,
            ((total_len >> 8) & 0xff) as u8,
        ];

        let mut cursor = usize::from(start_page) * 256;
        for byte in header.into_iter().chain(wire.into_iter()) {
            self.write_local_byte(cursor as u16, byte);
            cursor += 1;
            if cursor >= usize::from(self.pstop) * 256 {
                cursor = usize::from(self.pstart) * 256;
            }
        }

        self.curr = next_page as u8;
        self.rsr = rsr;
        self.isr |= ISR_PRX;
        self.rx_packets = self.rx_packets.wrapping_add(1);
        true
    }

    /// `$ECE000` からのオフセットに対する読み込みを処理する。
    pub(crate) fn read(&mut self, offset: u32) -> Option<u8> {
        if !self.enabled {
            return None;
        }
        if !(0x200..0x240).contains(&offset) {
            return Some(0xff);
        }
        let port = ((offset - 0x200) >> 1) as u8;
        let is_even = (offset & 1) == 0;
        Some(match port {
            0x00..=0x0f if !is_even => self.read_dp8390(port),
            0x10..=0x17 => self.read_data_port(is_even),
            0x18..=0x1f => {
                self.reset();
                0xff
            }
            _ => 0xff,
        })
    }

    /// `$ECE000` からのオフセットに対する書き込みを処理する。
    pub(crate) fn write(&mut self, offset: u32, value: u8) -> bool {
        if !self.enabled {
            return false;
        }
        if !(0x200..0x240).contains(&offset) {
            return true;
        }
        let port = ((offset - 0x200) >> 1) as u8;
        let is_even = (offset & 1) == 0;
        match port {
            0x00..=0x0f if !is_even => self.write_dp8390(port, value),
            0x10..=0x17 => self.write_data_port(is_even, value),
            0x18..=0x1f => self.reset(),
            _ => {}
        }
        true
    }

    /// DP8390コアレジスタ (`0x00..=0x0F`) を現在のページに応じて読み出す。
    fn read_dp8390(&self, reg: u8) -> u8 {
        if reg == 0x00 {
            return self.cr;
        }
        match self.cr >> 6 {
            0 => match reg {
                0x01 => self.rsar as u8,
                0x02 => (self.rsar >> 8) as u8,
                0x03 => self.bnry,
                0x04 => self.tsr,
                0x05 | 0x06 => 0,
                0x07 => self.isr,
                0x08 => self.rsar as u8,
                0x09 => (self.rsar >> 8) as u8,
                0x0c => self.rsr,
                0x0d..=0x0f => 0,
                _ => 0xff,
            },
            1 => match reg {
                0x01..=0x06 => self.par[usize::from(reg - 1)],
                0x07 => self.curr,
                0x08..=0x0f => self.mar[usize::from(reg - 8)],
                _ => 0xff,
            },
            2 => match reg {
                0x01 => self.pstart,
                0x02 => self.pstop,
                0x04 => self.tpsr,
                0x0c => self.rcr,
                0x0d => self.tcr,
                0x0e => self.dcr,
                0x0f => self.imr,
                _ => 0,
            },
            _ => 0xff,
        }
    }

    /// DP8390コアレジスタ (`0x00..=0x0F`) へ書き込む。
    fn write_dp8390(&mut self, reg: u8, value: u8) {
        if reg == 0x00 {
            self.write_command(value);
            return;
        }
        match self.cr >> 6 {
            0 => match reg {
                0x01 => self.pstart = value,
                0x02 => self.pstop = value,
                0x03 => self.bnry = value,
                0x04 => self.tpsr = value,
                0x05 => self.tbcr = (self.tbcr & 0xff00) | u16::from(value),
                0x06 => self.tbcr = (self.tbcr & 0x00ff) | (u16::from(value) << 8),
                // ISRはwrite-1-to-clear（RSTビットはコマンドで制御）
                0x07 => self.isr &= !(value & 0x7f),
                0x08 => self.rsar = (self.rsar & 0xff00) | u16::from(value),
                0x09 => self.rsar = (self.rsar & 0x00ff) | (u16::from(value) << 8),
                0x0a => self.rbcr = (self.rbcr & 0xff00) | u16::from(value),
                0x0b => self.rbcr = (self.rbcr & 0x00ff) | (u16::from(value) << 8),
                0x0c => self.rcr = value,
                0x0d => self.tcr = value,
                0x0e => self.dcr = value,
                0x0f => self.imr = value,
                _ => {}
            },
            1 => match reg {
                0x01..=0x06 => self.par[usize::from(reg - 1)] = value,
                0x07 => self.curr = value,
                0x08..=0x0f => self.mar[usize::from(reg - 8)] = value,
                _ => {}
            },
            _ => {}
        }
    }

    /// Command Register (`CR`) の遷移とRemote DMA / TX起動を処理する。
    fn write_command(&mut self, value: u8) {
        self.cr = value;
        if (value & CR_STP) != 0 {
            self.cr &= !CR_TXP;
            self.isr |= ISR_RST;
            self.dma_read_latch = None;
            self.dma_write_hi = None;
            return;
        }
        if (value & CR_STA) != 0 {
            self.isr &= !ISR_RST;
        }
        let dma_cmd = (value >> 3) & 0x07;
        if dma_cmd >= 4 {
            self.rbcr = 0;
            self.dma_read_latch = None;
            self.dma_write_hi = None;
        }
        if (value & CR_TXP) != 0 && (value & CR_STA) != 0 {
            self.transmit_packet();
        }
    }

    /// ローカルSRAMからEthernetフレームを読み出して送信する。
    fn transmit_packet(&mut self) {
        self.cr &= !CR_TXP;
        let len = usize::from(self.tbcr).min(MAX_ETHERNET_FRAME);
        if len < 14 {
            self.tsr = 0x01;
            self.isr |= ISR_PTX;
            return;
        }
        let start = usize::from(self.tpsr) * 256;
        let mut frame = Vec::with_capacity(len);
        for i in 0..len {
            frame.push(self.read_local_byte((start + i) as u16));
        }

        self.tsr = 0x01;
        self.isr |= ISR_PTX;
        self.tx_packets = self.tx_packets.wrapping_add(1);

        // TCRループバックモード（bits 2:1 != 0）は自局へ折り返す。
        if (self.tcr & 0x06) != 0 {
            self.receive_frame(&frame);
            return;
        }

        // 組み込み仮想ゲートウェイが応答できるフレーム（ARP/ICMP/DHCP）は即座に返信する。
        if self.virtual_gateway
            && let Some(reply) = virtual_net::handle_tx_frame(&frame)
        {
            self.receive_frame(&reply);
        }

        if self.tx_queue.len() >= MAX_QUEUED_FRAMES {
            self.tx_queue.pop_front();
        }
        self.tx_queue.push_back(frame);
    }

    /// NE2000 Remote DMAデータポート（8bit/16bit両対応）から読み出す。
    fn read_data_port(&mut self, is_even: bool) -> u8 {
        if !is_even && let Some(latched) = self.dma_read_latch.take() {
            return latched;
        }
        let wide = (self.dcr & DCR_WTS) != 0;
        if wide && is_even {
            let b0 = self.read_local_byte(self.rsar);
            let b1 = self.read_local_byte(self.rsar.wrapping_add(1));
            self.advance_remote_dma(2);
            if (self.dcr & DCR_BOS) != 0 {
                self.dma_read_latch = Some(b1);
                b0
            } else {
                self.dma_read_latch = Some(b0);
                b1
            }
        } else {
            let byte = self.read_local_byte(self.rsar);
            self.advance_remote_dma(1);
            byte
        }
    }

    /// NE2000 Remote DMAデータポート（8bit/16bit両対応）へ書き込む。
    fn write_data_port(&mut self, is_even: bool, value: u8) {
        let wide = (self.dcr & DCR_WTS) != 0;
        if wide && is_even {
            self.dma_write_hi = Some(value);
            return;
        }
        if wide && let Some(hi) = self.dma_write_hi.take() {
            let (b0, b1) = if (self.dcr & DCR_BOS) != 0 {
                (hi, value)
            } else {
                (value, hi)
            };
            self.write_local_byte(self.rsar, b0);
            self.write_local_byte(self.rsar.wrapping_add(1), b1);
            self.advance_remote_dma(2);
        } else {
            self.write_local_byte(self.rsar, value);
            self.advance_remote_dma(1);
        }
    }

    /// Remote DMAカウンタを更新し、完了時に `ISR.RDC` を立てる。
    fn advance_remote_dma(&mut self, step: u16) {
        self.rsar = self.rsar.wrapping_add(step);
        if self.rbcr > 0 {
            self.rbcr = self.rbcr.saturating_sub(step);
            if self.rbcr == 0 {
                self.isr |= ISR_RDC;
            }
        }
    }

    /// NE2000ローカルメモリ空間（PROM `0x0000..0x0020` / SRAM `0x4000..0x8000`）を読み出す。
    fn read_local_byte(&self, addr: u16) -> u8 {
        let a = usize::from(addr);
        if a < PROM_SIZE {
            return self.prom_byte(a);
        }
        if (LOCAL_RAM_BASE..LOCAL_RAM_BASE + LOCAL_RAM_SIZE).contains(&a) {
            return self.ram[a - LOCAL_RAM_BASE];
        }
        0xff
    }

    /// NE2000ローカルSRAM (`0x4000..0x8000`) へ書き込む。
    fn write_local_byte(&mut self, addr: u16, value: u8) {
        let a = usize::from(addr);
        if (LOCAL_RAM_BASE..LOCAL_RAM_BASE + LOCAL_RAM_SIZE).contains(&a) {
            self.ram[a - LOCAL_RAM_BASE] = value;
        }
    }

    /// 16bit NE2000標準フォーマットでMACアドレス＋`0x57, 0x57`署名のPROMを返す。
    fn prom_byte(&self, index: usize) -> u8 {
        let logical = index >> 1;
        match logical {
            0..=5 => self.mac[logical],
            14 | 15 => 0x57,
            _ => 0x00,
        }
    }

    /// 受信フィルタ（自局MAC・ブロードキャスト・マルチキャスト・プロミスキャス）を評価する。
    fn matches_receive_filter(&self, frame: &[u8]) -> Option<bool> {
        let dst = &frame[0..6];
        let is_broadcast = dst == [0xff; 6];
        let is_multicast = (dst[0] & 0x01) != 0;
        if (self.rcr & RCR_PRO) != 0 {
            return Some(is_multicast);
        }
        if is_broadcast {
            return ((self.rcr & RCR_AB) != 0).then_some(true);
        }
        if is_multicast {
            return ((self.rcr & RCR_AM) != 0).then_some(true);
        }
        (dst == self.par).then_some(false)
    }

    /// 受信リングの空きページ数を返す。
    fn free_ring_pages(&self) -> usize {
        let pstart = usize::from(self.pstart);
        let pstop = usize::from(self.pstop);
        let curr = usize::from(self.curr.clamp(self.pstart, self.pstop - 1));
        let bnry = usize::from(self.bnry.clamp(self.pstart, self.pstop - 1));
        let ring = pstop - pstart;
        let used = if curr >= bnry {
            curr - bnry
        } else {
            ring - (bnry - curr)
        };
        ring.saturating_sub(used + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 16bit NE2000 Remote DMA経由で `addr` から `len` バイトを読み出す補助関数。
    fn dma_read(nic: &mut NeptuneX, addr: u16, len: u16) -> Vec<u8> {
        nic.write(0x201, 0x22); // Page 0, STA, Abort DMA
        nic.write(0x21d, DCR_WTS); // 16-bit word transfer
        nic.write(0x211, addr as u8);
        nic.write(0x213, (addr >> 8) as u8);
        nic.write(0x215, len as u8);
        nic.write(0x217, (len >> 8) as u8);
        nic.write(0x201, 0x0a); // Remote Read + STA
        let mut out = Vec::with_capacity(usize::from(len));
        for _ in 0..(len / 2) {
            let hi = nic.read(0x220).unwrap();
            let lo = nic.read(0x221).unwrap();
            out.push(lo);
            out.push(hi);
        }
        out
    }

    /// 16bit NE2000 Remote DMA経由で `addr` へ書き込む補助関数。
    fn dma_write(nic: &mut NeptuneX, addr: u16, data: &[u8]) {
        let len = (data.len() + 1) & !1;
        nic.write(0x201, 0x22);
        nic.write(0x21d, DCR_WTS);
        nic.write(0x211, addr as u8);
        nic.write(0x213, (addr >> 8) as u8);
        nic.write(0x215, len as u8);
        nic.write(0x217, (len >> 8) as u8);
        nic.write(0x201, 0x12); // Remote Write + STA
        for pair in data.chunks(2) {
            let lo = pair[0];
            let hi = pair.get(1).copied().unwrap_or(0);
            nic.write(0x220, hi);
            nic.write(0x221, lo);
        }
    }

    #[test]
    fn prom_exposes_mac_and_ne2000_signature() {
        let mut nic = NeptuneX::default();
        assert_eq!(nic.read(0x201), None);
        nic.set_enabled(true);
        let prom = dma_read(&mut nic, 0, 32);
        for i in 0..6 {
            assert_eq!(prom[i * 2], DEFAULT_MAC[i]);
            assert_eq!(prom[i * 2 + 1], DEFAULT_MAC[i]);
        }
        assert_eq!(prom[28], 0x57);
        assert_eq!(prom[30], 0x57);
    }

    #[test]
    fn virtual_gateway_replies_to_arp_and_icmp_ping() {
        let mut nic = NeptuneX::default();
        nic.set_enabled(true);
        nic.set_virtual_gateway(true);

        // 受信リングを初期化 ($46..$80)
        nic.write(0x201, 0x21); // Page 0, STP
        nic.write(0x203, 0x46); // PSTART
        nic.write(0x205, 0x80); // PSTOP
        nic.write(0x207, 0x46); // BNRY
        nic.write(0x219, RCR_AB); // RCR: accept broadcast
        nic.write(0x21f, ISR_PRX | ISR_PTX); // IMR
        nic.write(0x201, 0x61); // Page 1, STP
        nic.write(0x20f, 0x47); // CURR
        nic.write(0x201, 0x22); // Page 0, STA

        // ARP Request for 10.0.2.2
        let mut arp = Vec::new();
        arp.extend_from_slice(&[0xff; 6]);
        arp.extend_from_slice(&DEFAULT_MAC);
        arp.extend_from_slice(&0x0806u16.to_be_bytes());
        arp.extend_from_slice(&[0, 1, 8, 0, 6, 4, 0, 1]);
        arp.extend_from_slice(&DEFAULT_MAC);
        arp.extend_from_slice(&virtual_net::GUEST_IP);
        arp.extend_from_slice(&[0; 6]);
        arp.extend_from_slice(&virtual_net::GATEWAY_IP);

        dma_write(&mut nic, 0x4000, &arp);
        nic.write(0x209, 0x40); // TPSR
        nic.write(0x20b, arp.len() as u8);
        nic.write(0x20d, 0);
        nic.write(0x201, 0x26); // STA + TXP

        assert!(nic.interrupt_pending());
        let isr = nic.read(0x20f).unwrap();
        assert_ne!(isr & ISR_PTX, 0);
        assert_ne!(isr & ISR_PRX, 0);

        // 受信リング先頭 ($4700) からARP応答を確認
        let rx = dma_read(&mut nic, 0x4700, 48);
        assert_eq!(rx[0] & 1, 1); // PRX
        assert_eq!(&rx[4..10], &DEFAULT_MAC);
        assert_eq!(&rx[10..16], &virtual_net::GATEWAY_MAC);
        assert_eq!(u16::from_be_bytes([rx[16], rx[17]]), 0x0806);
        assert_eq!(u16::from_be_bytes([rx[24], rx[25]]), 2); // ARP Reply

        // 送信キューからも外部ブリッジ向けフレームが取得できる
        let drained = nic.drain_tx();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0], arp);
    }

    #[test]
    fn virtual_gateway_replies_to_dhcp_discover() {
        let mut dhcp = vec![0u8; 14 + 20 + 8 + 244];
        dhcp[0..6].copy_from_slice(&[0xff; 6]);
        dhcp[6..12].copy_from_slice(&DEFAULT_MAC);
        dhcp[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
        // IPv4 header
        let ip_len = (dhcp.len() - 14) as u16;
        dhcp[14] = 0x45;
        dhcp[16..18].copy_from_slice(&ip_len.to_be_bytes());
        dhcp[23] = 17; // UDP
        dhcp[30..34].copy_from_slice(&[255, 255, 255, 255]);
        // UDP header (68 -> 67)
        dhcp[34..36].copy_from_slice(&68u16.to_be_bytes());
        dhcp[36..38].copy_from_slice(&67u16.to_be_bytes());
        let udp_len = (dhcp.len() - 34) as u16;
        dhcp[38..40].copy_from_slice(&udp_len.to_be_bytes());
        // BOOTP + DHCPDISCOVER
        let bootp = &mut dhcp[42..];
        bootp[0] = 1;
        bootp[1] = 1;
        bootp[2] = 6;
        bootp[4..8].copy_from_slice(&0x1234_5678u32.to_be_bytes());
        bootp[28..34].copy_from_slice(&DEFAULT_MAC);
        bootp[236..240].copy_from_slice(&[99, 130, 83, 99]);
        bootp[240..244].copy_from_slice(&[53, 1, 1, 255]);

        let reply = virtual_net::handle_tx_frame(&dhcp).expect("DHCP OFFER");
        assert_eq!(&reply[0..6], &DEFAULT_MAC);
        assert_eq!(&reply[42 + 16..42 + 20], &virtual_net::GUEST_IP);
        assert_eq!(&reply[42 + 240..42 + 243], &[53, 1, 2]); // OFFER
    }
}
