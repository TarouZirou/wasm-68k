//! CPUサイクルを基準に周辺イベントを決定論的に配送するスケジューラ。

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Event {
    Scanline,
    HorizontalSync,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Scheduler {
    now: u64,
    clock_hz: u32,
    lines_per_frame: u16,
    high_resolution: bool,
    line_phase: u64,
    next_hsync: u64,
    next_scanline: u64,
    hsync_pending: bool,
}

impl Scheduler {
    /// 必要な初期値と依存オブジェクトを設定し、利用可能なインスタンスを構築する。
    pub(crate) fn new(clock_hz: u32) -> Self {
        let mut scheduler = Self {
            now: 0,
            clock_hz,
            lines_per_frame: 568,
            high_resolution: false,
            line_phase: 0,
            next_hsync: 0,
            next_scanline: 0,
            hsync_pending: true,
        };
        scheduler.schedule_line_events(0);
        scheduler
    }

    /// 内部状態をリセットし、関連する周辺機器を起動直後の状態へ戻す。
    pub(crate) fn reset(&mut self) {
        *self = Self::new(self.clock_hz);
    }

    /// スケジューラ時計だけを `cycles` 分進める。後続の [`pop_due_event`](Self::pop_due_event) で
    /// 期限到達イベントをヒープ確保なしで順次取り出す。
    #[inline]
    pub(crate) fn advance_clock(&mut self, cycles: u32) {
        self.now = self.now.saturating_add(u64::from(cycles));
    }

    /// 現在時刻までに期限到達した次のイベントを1つ取り出す。
    #[inline]
    pub(crate) fn pop_due_event(&mut self) -> Option<Event> {
        if self.hsync_pending {
            if self.next_hsync <= self.now {
                self.hsync_pending = false;
                return Some(Event::HorizontalSync);
            }
            return None;
        }
        if self.next_scanline <= self.now {
            let at = self.next_scanline;
            self.schedule_line_events(at);
            return Some(Event::Scanline);
        }
        None
    }

    #[cfg(test)]
    /// 指定された時間またはクロック分だけ状態機械を進め、発生した事象を処理する。
    pub(crate) fn advance(&mut self, cycles: u32) -> Vec<Event> {
        let mut due = Vec::new();
        self.advance_clock(cycles);
        while let Some(event) = self.pop_due_event() {
            due.push(event);
        }
        due
    }

    /// 次のデバイスイベント境界までのCPUサイクル数。
    /// CPUはこの境界を越えない予算で実行し、イベント後のIRQを次命令へ反映する。
    #[inline]
    pub(crate) fn cycles_until_next_event(&self) -> u32 {
        let next_at = if self.hsync_pending {
            self.next_hsync
        } else {
            self.next_scanline
        };
        next_at
            .saturating_sub(self.now)
            .clamp(1, u64::from(u32::MAX)) as u32
    }

    /// MFP GPIP bit 7へ入力する水平同期レベル。
    ///
    /// 次のイベントが同期パルス開始なら現在はhigh、走査線終端なら現在はlow。
    /// イベント境界でCPU実行を区切るため、guestのbusy loopからも両edgeを観測できる。
    #[inline]
    pub(crate) fn horizontal_sync_high(&self) -> bool {
        self.hsync_pending
    }

    /// 指定値を内部状態へ反映し、依存する設定や派生値も更新する。
    pub(crate) fn set_video_timing(&mut self, lines: u16, high_resolution: bool) {
        let lines = lines.max(1);
        if self.lines_per_frame != lines || self.high_resolution != high_resolution {
            self.lines_per_frame = lines;
            self.high_resolution = high_resolution;
            self.line_phase = 0;
            // 旧タイミングで予約済みの次走査線を破棄する。CRTC設定変更時点から
            // 新タイミングを適用し、1走査線分の古い周期を残さない。
            self.schedule_line_events(self.now);
        }
    }

    /// 現在走査線の表示開始・ラスタ・同期イベントをスケジューラへ登録する。
    #[inline]
    fn schedule_line_events(&mut self, from: u64) {
        // 映像発振器はCPUクロックと独立している。10MHz機換算の1フレーム
        // 周期を機種別CPUクロックへ有理数で換算し、端数を累積する。
        const REFERENCE_CPU_HZ: u64 = 10_000_000;
        let reference_frame_cycles = if self.high_resolution {
            180_310
        } else {
            162_707
        };
        let numerator = u64::from(self.clock_hz) * reference_frame_cycles;
        let denominator = REFERENCE_CPU_HZ * u64::from(self.lines_per_frame);
        let base = (numerator / denominator).max(1);
        self.line_phase = self.line_phase.saturating_add(numerator % denominator);
        let carry = self.line_phase / denominator;
        self.line_phase %= denominator;
        let line_cycles = base.saturating_add(carry);
        // 水平同期は走査線末尾の短いactive-low pulseとして扱う。正確な幅より、
        // GPIPをpollするソフトが両edgeを決定論的に観測できることを優先する。
        self.next_hsync = from.saturating_add((line_cycles.saturating_mul(7) / 8).max(1));
        self.next_scanline = from.saturating_add(line_cycles);
        self.hsync_pending = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    /// `preserves_fractional_scanline_cycles_without_drift` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn preserves_fractional_scanline_cycles_without_drift() {
        let mut scheduler = Scheduler::new(10_000_000);
        assert_eq!(scheduler.advance(250), vec![Event::HorizontalSync]);
        assert!(!scheduler.horizontal_sync_high());
        assert!(scheduler.advance(35).is_empty());
        assert_eq!(scheduler.advance(1), vec![Event::Scanline]);
        assert!(scheduler.horizontal_sync_high());
        let events = scheduler.advance(162_421);
        assert_eq!(
            events
                .iter()
                .filter(|event| **event == Event::Scanline)
                .count(),
            567
        );
    }

    #[test]
    /// `a_large_slice_delivers_every_due_event` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn a_large_slice_delivers_every_due_event() {
        let mut scheduler = Scheduler::new(10_000_000);
        let events = scheduler.advance(162_707);
        assert_eq!(
            events
                .iter()
                .filter(|event| **event == Event::Scanline)
                .count(),
            568
        );
        assert_eq!(events.len(), 568 * 2);
    }

    #[test]
    /// `exposes_exact_next_event_boundary` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn exposes_exact_next_event_boundary() {
        let mut scheduler = Scheduler::new(10_000_000);
        assert_eq!(scheduler.cycles_until_next_event(), 250);
        assert!(scheduler.advance(100).is_empty());
        assert_eq!(scheduler.cycles_until_next_event(), 150);
        assert_eq!(scheduler.advance(150), vec![Event::HorizontalSync]);
        assert_eq!(scheduler.cycles_until_next_event(), 36);
        assert_eq!(scheduler.advance(36), vec![Event::Scanline]);
        assert!(scheduler.cycles_until_next_event() >= 250);
    }

    #[test]
    /// `high_resolution_and_machine_clock_scale_without_drift` が想定する振る舞いを満たし、回帰がないことを検証する。
    fn high_resolution_and_machine_clock_scale_without_drift() {
        let mut scheduler = Scheduler::new(25_000_000);
        scheduler.set_video_timing(568, true);
        assert_eq!(
            scheduler
                .advance(450_775)
                .iter()
                .filter(|event| **event == Event::Scanline)
                .count(),
            568
        );
    }
}
