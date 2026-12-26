//! Counters that say whether windows are still being drawn, for the app's periodic health line and its stall
//! watchdog: how many frames were asked for and presented, how many draws failed and why, whether the vsync thread
//! still ticks, and how device recoveries went. Every update is a relaxed atomic (or a short lock on a failure path),
//! so keeping them costs nothing a frame would notice.

use std::{
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// Milliseconds since the counters were first touched; 0 is kept to mean "never".
fn now_ms() -> u64 {
    epoch().elapsed().as_millis() as u64 + 1
}

static FRAMES_REQUESTED: AtomicU64 = AtomicU64::new(0);
static DRAWS: AtomicU64 = AtomicU64::new(0);
static FRAMES_PRESENTED: AtomicU64 = AtomicU64::new(0);
static DRAW_FAILURES: AtomicU64 = AtomicU64::new(0);
static DRAWS_SKIPPED_DEVICE_LOST: AtomicU64 = AtomicU64::new(0);
static MISSING_FRAME_CALLBACK: AtomicU64 = AtomicU64::new(0);
static REENTRANT_DRAWS_DEFERRED: AtomicU64 = AtomicU64::new(0);
static DEVICE_LOSSES: AtomicU64 = AtomicU64::new(0);
static DEVICE_RECOVERIES: AtomicU64 = AtomicU64::new(0);
static DEVICE_RECOVERY_FAILURES: AtomicU64 = AtomicU64::new(0);
static VSYNC_RESTARTS: AtomicU64 = AtomicU64::new(0);
static LAST_PRESENT_MS: AtomicU64 = AtomicU64::new(0);
static LAST_REQUEST_MS: AtomicU64 = AtomicU64::new(0);
static LAST_VSYNC_TICK_MS: AtomicU64 = AtomicU64::new(0);
static LAST_WAKE_MS: AtomicU64 = AtomicU64::new(0);
static LAST_ERROR: Mutex<Option<String>> = Mutex::new(None);

/// A window's frame request ran.
pub(crate) fn frame_requested() {
    FRAMES_REQUESTED.fetch_add(1, Ordering::Relaxed);
    LAST_REQUEST_MS.store(now_ms(), Ordering::Relaxed);
}

/// GPUI handed a scene to the renderer to draw and present.
pub(crate) fn draw_started() {
    DRAWS.fetch_add(1, Ordering::Relaxed);
}

/// A scene reached the screen.
pub(crate) fn presented() {
    FRAMES_PRESENTED.fetch_add(1, Ordering::Relaxed);
    LAST_PRESENT_MS.store(now_ms(), Ordering::Relaxed);
}

/// A draw was skipped because the renderer waits for its device to be recreated.
pub(crate) fn draw_skipped_device_lost() {
    DRAWS_SKIPPED_DEVICE_LOST.fetch_add(1, Ordering::Relaxed);
}

/// Whether any window has run a frame request yet.
pub(crate) fn any_frame_requested() -> bool {
    FRAMES_REQUESTED.load(Ordering::Relaxed) > 0
}

/// A paint arrived while the window had no frame callback to run.
pub(crate) fn missing_frame_callback() -> u64 {
    MISSING_FRAME_CALLBACK.fetch_add(1, Ordering::Relaxed) + 1
}

/// A paint arrived while another window was drawing.
pub(crate) fn reentrant_draw_deferred() {
    REENTRANT_DRAWS_DEFERRED.fetch_add(1, Ordering::Relaxed);
}

/// A window wants frames again.
pub(crate) fn woken() {
    LAST_WAKE_MS.store(now_ms(), Ordering::Relaxed);
}

/// The vsync thread went round its loop once.
pub(crate) fn vsync_tick() {
    LAST_VSYNC_TICK_MS.store(now_ms(), Ordering::Relaxed);
}

pub(crate) fn vsync_restarted() {
    VSYNC_RESTARTS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn device_lost() {
    DEVICE_LOSSES.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn device_recovered() {
    DEVICE_RECOVERIES.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn device_recovery_failed(error: &str) {
    DEVICE_RECOVERY_FAILURES.fetch_add(1, Ordering::Relaxed);
    set_last_error(format!("device recovery: {error}"));
}

/// A draw or present failed. Returns how many have failed in all.
pub(crate) fn draw_failed(error: &str) -> u64 {
    set_last_error(format!("draw: {error}"));
    DRAW_FAILURES.fetch_add(1, Ordering::Relaxed) + 1
}

fn set_last_error(error: String) {
    if let Ok(mut last) = LAST_ERROR.lock() {
        *last = Some(error);
    }
}

/// Lets a repeated message through at most once per `interval`, counting the ones held back.
pub(crate) struct RateLimit {
    last_ms: AtomicU64,
    held: AtomicU64,
    interval_ms: u64,
}

impl RateLimit {
    pub(crate) const fn new(interval: Duration) -> Self {
        Self {
            last_ms: AtomicU64::new(0),
            held: AtomicU64::new(0),
            interval_ms: interval.as_millis() as u64,
        }
    }

    /// `Some(held back since the last one)` when the message may be written now.
    pub(crate) fn allow(&self) -> Option<u64> {
        let now = now_ms();
        let last = self.last_ms.load(Ordering::Relaxed);
        if last != 0 && now.saturating_sub(last) < self.interval_ms {
            self.held.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        if self
            .last_ms
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
        {
            self.held.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        Some(self.held.swap(0, Ordering::Relaxed))
    }
}

/// What the Windows platform knows about drawing, at one moment. Counts are totals since start: compare two
/// snapshots for rates.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RenderHealth {
    /// Frame requests run by the windows (one per paint).
    pub frames_requested: u64,
    /// Scenes handed to the renderer.
    pub draws: u64,
    /// Scenes that reached the screen.
    pub frames_presented: u64,
    /// Draws or presents that failed.
    pub draw_failures: u64,
    /// Draws skipped while a lost device was being recreated.
    pub draws_skipped_device_lost: u64,
    /// Paints that found no frame callback to run.
    pub missing_frame_callback: u64,
    /// Paints deferred because another draw was running.
    pub reentrant_draws_deferred: u64,
    pub device_losses: u64,
    pub device_recoveries: u64,
    pub device_recovery_failures: u64,
    /// Times the vsync thread was started again after it stopped.
    pub vsync_restarts: u64,
    /// How long ago the last frame was presented, the last frame request ran, the vsync thread ticked and a window
    /// was woken. `None`: never.
    pub since_present: Option<Duration>,
    pub since_request: Option<Duration>,
    pub since_vsync_tick: Option<Duration>,
    pub since_wake: Option<Duration>,
    /// The last draw or recovery error, as the platform described it (an HRESULT and what failed; no content).
    pub last_error: Option<String>,
}

fn since(ms: u64, now: u64) -> Option<Duration> {
    (ms != 0).then(|| Duration::from_millis(now.saturating_sub(ms)))
}

/// The counters now.
pub fn render_health() -> RenderHealth {
    let now = now_ms();
    RenderHealth {
        frames_requested: FRAMES_REQUESTED.load(Ordering::Relaxed),
        draws: DRAWS.load(Ordering::Relaxed),
        frames_presented: FRAMES_PRESENTED.load(Ordering::Relaxed),
        draw_failures: DRAW_FAILURES.load(Ordering::Relaxed),
        draws_skipped_device_lost: DRAWS_SKIPPED_DEVICE_LOST.load(Ordering::Relaxed),
        missing_frame_callback: MISSING_FRAME_CALLBACK.load(Ordering::Relaxed),
        reentrant_draws_deferred: REENTRANT_DRAWS_DEFERRED.load(Ordering::Relaxed),
        device_losses: DEVICE_LOSSES.load(Ordering::Relaxed),
        device_recoveries: DEVICE_RECOVERIES.load(Ordering::Relaxed),
        device_recovery_failures: DEVICE_RECOVERY_FAILURES.load(Ordering::Relaxed),
        vsync_restarts: VSYNC_RESTARTS.load(Ordering::Relaxed),
        since_present: since(LAST_PRESENT_MS.load(Ordering::Relaxed), now),
        since_request: since(LAST_REQUEST_MS.load(Ordering::Relaxed), now),
        since_vsync_tick: since(LAST_VSYNC_TICK_MS.load(Ordering::Relaxed), now),
        since_wake: since(LAST_WAKE_MS.load(Ordering::Relaxed), now),
        last_error: LAST_ERROR.lock().ok().and_then(|last| last.clone()),
    }
}

/// Test hooks: make the next draws fail, or ask for the devices to be recreated, as a lost device would.
#[cfg(feature = "test-support")]
pub mod testing {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    pub(crate) static FAIL_DRAWS: AtomicU64 = AtomicU64::new(0);
    pub(crate) static FAIL_PATH_TEXTURES: AtomicU64 = AtomicU64::new(0);
    pub(crate) static RECREATE_DEVICES: AtomicBool = AtomicBool::new(false);
    pub(crate) static FAIL_RENDERER_RECREATIONS: AtomicU64 = AtomicU64::new(0);

    /// The next `count` attempts of a window's renderer to recreate itself on new devices fail after it has let go of
    /// the old ones, as with a driver that refuses new devices for a while. A recovery makes five attempts.
    pub fn fail_next_renderer_recreations(count: u64) {
        FAIL_RENDERER_RECREATIONS.store(count, Ordering::Relaxed);
    }

    /// The next `count` draws fail before presenting.
    pub fn fail_next_draws(count: u64) {
        FAIL_DRAWS.store(count, Ordering::Relaxed);
    }

    /// The next `count` path or blur texture creations fail, as an allocation would when video memory runs out.
    pub fn fail_next_path_textures(count: u64) {
        FAIL_PATH_TEXTURES.store(count, Ordering::Relaxed);
    }

    /// The vsync thread recreates the devices at its next tick, as after a lost device.
    pub fn recreate_devices() {
        RECREATE_DEVICES.store(true, Ordering::Relaxed);
    }

    pub(crate) fn take(counter: &AtomicU64) -> bool {
        counter
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(1)
            })
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rate_limit_lets_one_through_and_counts_the_rest() {
        let limit = RateLimit::new(Duration::from_millis(200));
        assert_eq!(limit.allow(), Some(0));
        assert_eq!(limit.allow(), None);
        assert_eq!(limit.allow(), None);
        // Past the interval the next one reports the two held back.
        std::thread::sleep(Duration::from_millis(250));
        assert_eq!(limit.allow(), Some(2));
    }
}
