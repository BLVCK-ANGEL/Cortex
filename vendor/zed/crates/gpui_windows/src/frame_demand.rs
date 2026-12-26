//! Which windows the vsync thread invalidates.
//!
//! The vsync thread used to invalidate every window on every vsync, so an idle window still took a `WM_PAINT` and a
//! frame request at the display's rate, and a minimized one its message round trip. Now each window has a
//! [`FrameDemand`], the same model as the paused display link of macOS (`gpui_macos::display_link`): a window wants
//! frames from a wake (it became dirty, it asked for a next-frame callback, it needs a present) until a frame passes
//! that neither drew nor was woken again. While no shown window wants frames, the vsync thread sleeps on the
//! [`VsyncGate`] instead of waiting for vblanks.
//!
//! The clock the vsync thread waits on can tick faster than the monitor a window is on (the compositor clock follows
//! the fastest display, and with mixed refresh rates that is not every window's). [`pace`] lets each window through
//! at its own monitor's rate.

use std::{
    sync::{
        Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

/// How long the vsync thread sleeps before it looks again by itself. It then invalidates every shown window once,
/// so a window that stayed dirty without a wake (a frame skipped while it was being resized, say) is drawn within
/// this time.
pub(crate) const IDLE_SWEEP: Duration = Duration::from_secs(1);

/// Wakes the vsync thread when a window starts wanting frames.
pub(crate) struct VsyncGate {
    woken: Mutex<bool>,
    condvar: Condvar,
}

impl VsyncGate {
    pub(crate) const fn new() -> Self {
        Self {
            woken: Mutex::new(false),
            condvar: Condvar::new(),
        }
    }

    pub(crate) fn notify(&self) {
        if let Ok(mut woken) = self.woken.lock() {
            *woken = true;
        }
        self.condvar.notify_all();
    }

    /// Sleeps until [`Self::notify`] or `timeout`. Whether it was notified.
    pub(crate) fn wait(&self, timeout: Duration) -> bool {
        let Ok(woken) = self.woken.lock() else {
            return false;
        };
        let Ok((mut woken, _)) = self
            .condvar
            .wait_timeout_while(woken, timeout, |woken| !*woken)
        else {
            return false;
        };
        std::mem::replace(&mut *woken, false)
    }
}

/// The one vsync thread's gate (a process has one Windows platform).
pub(crate) static VSYNC_GATE: VsyncGate = VsyncGate::new();

/// Whether one window wants frames from the vsync thread.
pub(crate) struct FrameDemand {
    wanted: AtomicBool,
    woken: AtomicBool,
    drew: AtomicBool,
    occluded: AtomicBool,
    dirty_while_occluded: AtomicBool,
    gate: &'static VsyncGate,
    /// The refresh period of the window's monitor in nanoseconds; 0 while unknown (every tick lets it through).
    interval: AtomicU64,
    /// When the next tick for the window is due, in nanoseconds of the vsync thread's clock (only that thread uses it).
    due: AtomicU64,
}

impl FrameDemand {
    /// A new window wants its first frames.
    pub(crate) fn new() -> Self {
        Self::with_gate(&VSYNC_GATE)
    }

    pub(crate) fn with_gate(gate: &'static VsyncGate) -> Self {
        Self {
            wanted: AtomicBool::new(true),
            woken: AtomicBool::new(false),
            drew: AtomicBool::new(false),
            occluded: AtomicBool::new(false),
            dirty_while_occluded: AtomicBool::new(false),
            gate,
            interval: AtomicU64::new(0),
            due: AtomicU64::new(0),
        }
    }

    /// Marks the window as completely covered by another opaque window. While occluded, wakes record
    /// `dirty_while_occluded` without waking the vsync thread, and `wanted()` returns `false`.
    /// Clearing occlusion immediately wakes the window so the first visible frame renders without delay.
    pub(crate) fn set_occluded(&self, occluded: bool) {
        let prev = self.occluded.swap(occluded, Ordering::AcqRel);
        if occluded {
            if self.wanted.swap(false, Ordering::AcqRel) {
                self.dirty_while_occluded.store(true, Ordering::Release);
            }
        } else {
            let was_dirty = self.dirty_while_occluded.swap(false, Ordering::AcqRel);
            if prev || was_dirty {
                self.wake();
            }
        }
    }

    /// The window was just added to the windows the vsync thread looks at. Its demand starts set, so its wakes
    /// do not notify the gate: without this, a vsync thread asleep while no window wanted frames would not draw the
    /// new window before its next idle sweep.
    pub(crate) fn announce(&self) {
        if self.wanted() {
            self.gate.notify();
        }
    }

    /// Whether the window is currently marked fully occluded.
    pub(crate) fn is_occluded(&self) -> bool {
        self.occluded.load(Ordering::Acquire)
    }

    /// Records that a skipped paint occurred while occluded so uncovering triggers a fresh frame.
    pub(crate) fn note_occluded_dirty(&self) {
        self.dirty_while_occluded.store(true, Ordering::Release);
    }

    /// Something changed or asked for a frame: the window wants frames again.
    pub(crate) fn wake(&self) {
        if self.occluded.load(Ordering::Acquire) {
            self.dirty_while_occluded.store(true, Ordering::Release);
            return;
        }
        crate::health::woken();
        self.woken.store(true, Ordering::Release);
        if !self.wanted.swap(true, Ordering::AcqRel) {
            self.gate.notify();
        }
    }

    /// Whether the vsync thread invalidates the window at the next vsync.
    pub(crate) fn wanted(&self) -> bool {
        !self.occluded.load(Ordering::Acquire) && self.wanted.load(Ordering::Acquire)
    }

    /// The window is now on a monitor refreshing every `interval` (`None`: not known).
    pub(crate) fn set_refresh_interval(&self, interval: Option<Duration>) {
        let nanos = interval.map_or(0, |interval| interval.as_nanos() as u64);
        self.interval.store(nanos, Ordering::Release);
    }

    /// Called by the vsync thread on each tick at `now_ns`, with the clock's measured period: whether this tick is
    /// one of the window's own monitor's.
    pub(crate) fn tick_due(&self, now_ns: u64, clock_ns: u64) -> bool {
        let interval = self.interval.load(Ordering::Acquire);
        let (due, next) = pace(now_ns, interval, self.due.load(Ordering::Relaxed), clock_ns);
        self.due.store(next, Ordering::Relaxed);
        due
    }

    /// A frame request begins: wakes from here on are for the next frame.
    pub(crate) fn begin_frame(&self) {
        self.woken.store(false, Ordering::Release);
        self.drew.store(false, Ordering::Release);
    }

    /// The frame drew a scene.
    pub(crate) fn drew(&self) {
        self.drew.store(true, Ordering::Release);
    }

    /// The frame request ended. A frame that drew nothing and asked for nothing ends the demand; one that drew keeps
    /// it for one more frame (a drawn frame often leaves work for the next), as the macOS link does. Whether the
    /// window still wants frames.
    pub(crate) fn end_frame(&self) -> bool {
        let keep = self.drew.load(Ordering::Acquire) || self.woken.load(Ordering::Acquire);
        if self.occluded.load(Ordering::Acquire) {
            if keep {
                self.dirty_while_occluded.store(true, Ordering::Release);
            }
            self.wanted.store(false, Ordering::Release);
            return false;
        }
        if keep {
            if !self.wanted.swap(true, Ordering::AcqRel) {
                self.gate.notify();
            }
        } else {
            self.wanted.store(false, Ordering::Release);
            // A wake that raced with the store above must not be lost.
            if self.woken.load(Ordering::Acquire) {
                self.wake();
            }
        }
        keep
    }
}

/// Decimates a clock of period `clock` to a window's refresh `interval`. A clock that is not clearly faster than the
/// window (the same monitor, whose mode reports a whole number of hertz: 59 for 59.94) lets every tick through.
/// Otherwise a tick at `now` is let through when it comes no earlier than half a clock period before the window's
/// `due` time; the next due time then follows one `interval` later, keeping the cadence through small jitter, or
/// starts again from `now` after the window was left behind (an idle stretch or a long frame). An `interval` of 0
/// (unknown) lets every tick through. All times in nanoseconds. Returns whether the tick is let through and the due
/// time that follows.
pub(crate) fn pace(now: u64, interval: u64, due: u64, clock: u64) -> (bool, u64) {
    // Within 15 %: one monitor's clock, rounded rates and measurement noise.
    if interval == 0 || clock.saturating_mul(100) >= interval.saturating_mul(85) {
        return (true, now);
    }
    // More than half the window's own period would let two ticks through in one period.
    let tolerance = (clock / 2).min(interval / 2);
    if now.saturating_add(tolerance) < due {
        return (false, due);
    }
    let next = due.saturating_add(interval);
    let next = if next.saturating_add(tolerance) <= now {
        now.saturating_add(interval)
    } else {
        next
    };
    (true, next)
}

/// Follows the period of the clock the vsync thread waits on, from the gaps between ticks that came back to back
/// (a gap after an idle sleep says nothing about the clock).
pub(crate) struct ClockPeriod {
    nanos: u64,
}

impl ClockPeriod {
    /// Longer gaps are not one period of a display clock (15 Hz and slower).
    const LONGEST: u64 = 66_666_667;

    pub(crate) fn new(initial: Duration) -> Self {
        Self {
            nanos: (initial.as_nanos() as u64).clamp(1, Self::LONGEST),
        }
    }

    pub(crate) fn observe(&mut self, gap_ns: u64) {
        if gap_ns == 0 || gap_ns > Self::LONGEST {
            return;
        }
        // An average over about eight ticks: steady through jitter, quick after a mode change.
        self.nanos = (self.nanos * 7 + gap_ns) / 8;
    }

    pub(crate) fn nanos(&self) -> u64 {
        self.nanos
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn demand() -> FrameDemand {
        static GATE: VsyncGate = VsyncGate::new();
        FrameDemand::with_gate(&GATE)
    }

    #[test]
    fn a_new_window_wakes_a_sleeping_vsync_thread_once_announced() {
        static GATE: VsyncGate = VsyncGate::new();
        let demand = FrameDemand::with_gate(&GATE);
        // Its own wakes do not reach the gate: the demand is already set.
        demand.wake();
        assert!(
            !GATE.wait(Duration::ZERO),
            "a wake of a new window is silent"
        );
        demand.announce();
        assert!(
            GATE.wait(Duration::ZERO),
            "announcing it wakes the vsync thread"
        );
        demand.set_occluded(true);
        demand.announce();
        assert!(
            !GATE.wait(Duration::ZERO),
            "an occluded window wants no frames"
        );
    }

    #[test]
    fn an_idle_window_stops_wanting_frames_after_one_empty_frame() {
        let demand = demand();
        assert!(demand.wanted(), "a new window wants its first frames");
        demand.begin_frame();
        demand.drew();
        assert!(
            demand.end_frame(),
            "a drawn frame keeps the demand one more frame"
        );
        demand.begin_frame();
        assert!(!demand.end_frame(), "an empty frame ends it");
        assert!(!demand.wanted());
    }

    #[test]
    fn a_wake_brings_the_frames_back_and_an_animation_keeps_them() {
        let demand = demand();
        demand.begin_frame();
        demand.end_frame();
        assert!(!demand.wanted());
        demand.wake();
        assert!(demand.wanted());
        for _ in 0..3 {
            demand.begin_frame();
            // The animation asks for its next frame during this one.
            demand.wake();
            assert!(demand.end_frame());
        }
        demand.begin_frame();
        demand.drew();
        assert!(demand.end_frame());
        demand.begin_frame();
        assert!(!demand.end_frame());
    }

    #[test]
    fn the_gate_wakes_a_sleeping_thread_and_times_out_otherwise() {
        static GATE: VsyncGate = VsyncGate::new();
        assert!(!GATE.wait(Duration::from_millis(1)));
        let waiter = std::thread::spawn(|| GATE.wait(Duration::from_secs(10)));
        std::thread::sleep(Duration::from_millis(20));
        let demand = FrameDemand::with_gate(&GATE);
        demand.begin_frame();
        demand.end_frame();
        demand.wake();
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn occluded_window_suppresses_wakes_until_uncovered() {
        static GATE: VsyncGate = VsyncGate::new();
        let demand = FrameDemand::with_gate(&GATE);
        demand.begin_frame();
        demand.end_frame();
        assert!(!demand.wanted());

        demand.set_occluded(true);
        assert!(demand.is_occluded());
        demand.wake();
        assert!(!demand.wanted(), "wake while occluded must not mark wanted");
        assert!(
            !GATE.wait(Duration::from_millis(5)),
            "wake while occluded must not notify VsyncGate"
        );

        demand.begin_frame();
        demand.drew();
        assert!(
            !demand.end_frame(),
            "end_frame while occluded must not keep vsync demand"
        );
        assert!(!demand.wanted());

        let waiter = std::thread::spawn(|| GATE.wait(Duration::from_secs(5)));
        std::thread::sleep(Duration::from_millis(15));
        demand.set_occluded(false);
        assert!(!demand.is_occluded());
        assert!(demand.wanted(), "uncovering must immediately resume frames");
        assert!(waiter.join().unwrap(), "uncovering must notify VsyncGate");
    }

    const SECOND: u64 = 1_000_000_000;

    /// How many of one second of ticks at `clock_hz` a window at `window_hz` lets through. `jitter` moves every
    /// other tick early and the ones between late by that share of the clock's period, as `DwmFlush` does.
    fn frames_in_one_second(clock_hz: f64, window_hz: f64, jitter: f64) -> u64 {
        let period = (SECOND as f64 / clock_hz) as u64;
        let interval = (SECOND as f64 / window_hz) as u64;
        let ticks = clock_hz.round() as u64;
        let mut clock = ClockPeriod::new(Duration::from_nanos(period));
        let mut due = 0;
        let mut frames = 0;
        let mut last = None;
        for tick in 0..ticks {
            let shift = (period as f64 * jitter) as u64;
            let ideal = SECOND + tick * period;
            let now = if tick % 2 == 0 {
                ideal - shift
            } else {
                ideal + shift
            };
            if let Some(last) = last {
                clock.observe(now - last);
            }
            last = Some(now);
            let (through, next) = pace(now, interval, due, clock.nanos());
            due = next;
            frames += u64::from(through);
        }
        frames
    }

    #[test]
    fn a_window_draws_at_its_own_monitors_rate_on_a_faster_clock() {
        let rates = [60, 120, 144, 165, 240];
        for clock in rates.iter().copied().chain([260]) {
            for window in rates {
                let frames = frames_in_one_second(clock as f64, window as f64, 0.);
                // A clock within 15 % of the window's rate is taken to be its own monitor's.
                let expected = if clock * 85 > window * 100 {
                    window
                } else {
                    clock
                };
                assert!(
                    frames.abs_diff(expected) <= 1,
                    "clock {clock} Hz, window {window} Hz: {frames} frames, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn a_jittery_clock_at_the_windows_own_rate_loses_no_frame() {
        for hz in [60, 120, 144, 165, 240] {
            // DwmFlush on a 260 Hz desktop returned between 2.3 and 5.5 ms for a 3.85 ms period (about 40 %).
            let frames = frames_in_one_second(hz as f64, hz as f64, 0.4);
            assert_eq!(frames, hz, "{hz} Hz");
        }
    }

    #[test]
    fn a_fractional_mode_reported_as_whole_hertz_loses_no_frame() {
        // The clock runs at the mode's real rate; the window's interval comes from the rounded-down `dmDisplayFrequency`.
        for (real, reported) in [(59.94, 59.), (119.88, 119.), (143.86, 143.), (164.83, 164.)] {
            let frames = frames_in_one_second(real, reported, 0.2);
            assert_eq!(
                frames,
                (real as f64).round() as u64,
                "{real} Hz reported as {reported}"
            );
        }
    }

    #[test]
    fn an_unknown_rate_takes_every_tick_and_a_late_window_restarts_its_cadence() {
        assert_eq!(pace(5, 0, 1_000, 0), (true, 5));
        let interval = SECOND / 144;
        // Woken after a second of idle: drawn at once, the next one period later.
        let clock = SECOND / 240;
        let (through, due) = pace(10 * SECOND, interval, SECOND, clock);
        assert!(through);
        assert_eq!(due, 10 * SECOND + interval);
        // A tick far too early for the window waits.
        assert_eq!(pace(due - interval / 2, interval, due, clock), (false, due));
    }

    #[test]
    fn the_clock_period_ignores_idle_gaps() {
        let mut clock = ClockPeriod::new(Duration::from_nanos(SECOND / 60));
        for _ in 0..160 {
            clock.observe(SECOND / 240);
        }
        clock.observe(SECOND);
        assert!(clock.nanos().abs_diff(SECOND / 240) < 1_000);
    }
}
