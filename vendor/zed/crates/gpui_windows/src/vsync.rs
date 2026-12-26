use std::{
    sync::LazyLock,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use gpui::FrameRequestSource;
use gpui_util::ResultExt;
use windows::{
    Win32::{
        Foundation::{HANDLE, HWND},
        Graphics::Dwm::{DWM_TIMING_INFO, DwmFlush, DwmGetCompositionTimingInfo},
        System::{
            LibraryLoader::{GetProcAddress, LoadLibraryW},
            Performance::QueryPerformanceFrequency,
        },
    },
    core::{s, w},
};

static QPC_TICKS_PER_SECOND: LazyLock<u64> = LazyLock::new(|| {
    let mut frequency = 0;
    // On systems that run Windows XP or later, the function will always succeed and
    // will thus never return zero.
    unsafe { QueryPerformanceFrequency(&mut frequency).unwrap() };
    frequency as u64
});

const VSYNC_INTERVAL_THRESHOLD: Duration = Duration::from_millis(1);
const DEFAULT_VSYNC_INTERVAL: Duration = Duration::from_micros(16_666); // ~60Hz

pub(crate) struct VSyncProvider {
    interval: Duration,
    f: Box<dyn Fn() -> bool>,
}

/// `DCompositionWaitForCompositorClock` (Windows 11; dcomp.dll of Windows 10 lacks it, so it is looked up).
type WaitForCompositorClock = unsafe extern "system" fn(u32, *const HANDLE, u32) -> u32;

/// The compositor clock, when the system has it.
///
/// `DwmFlush` waits for the next composition, and `IDXGIOutput::WaitForVBlank` "always uses the cadence of the
/// primary monitor, regardless of what window the application is displayed on" (Microsoft's compositor clock
/// documentation): with a 60 Hz primary and a 144 Hz monitor beside it, a window on the fast one drew at 60 Hz. The
/// compositor clock is "not necessarily sourced from the primary display"; each window is then paced to its own
/// monitor (`frame_demand::pace`). On a single 260 Hz monitor it also ticked steadier: 3.82 to 3.87 ms (10th to 90th
/// percentile) against 2.3 to 5.5 ms for `DwmFlush`.
fn compositor_clock() -> Option<WaitForCompositorClock> {
    if std::env::var("GPUI_WINDOWS_VSYNC").as_deref() == Ok("dwm_flush") {
        return None;
    }
    // SAFETY: dcomp.dll is a system library, loaded by DirectComposition anyway; the export, when present, has the
    // documented signature.
    unsafe {
        let module = LoadLibraryW(w!("dcomp.dll")).ok()?;
        let address = GetProcAddress(module, s!("DCompositionWaitForCompositorClock"))?;
        Some(std::mem::transmute::<
            unsafe extern "system" fn() -> isize,
            WaitForCompositorClock,
        >(address))
    }
}

/// How long a wait for the compositor clock may take before it counts as stopped (a desktop that is not shown).
const COMPOSITOR_CLOCK_TIMEOUT_MS: u32 = 50;
/// After the compositor clock timed out, `DwmFlush` paces the thread for this long before the clock is tried again.
const COMPOSITOR_CLOCK_RETRY: Duration = Duration::from_secs(1);
const WAIT_OBJECT_0: u32 = 0;

/// Waits on the compositor clock, or on `DwmFlush` for a while after the clock timed out, so a desktop where it
/// does not tick is paced as it was before.
fn compositor_clock_or_flush(wait: WaitForCompositorClock) -> Box<dyn Fn() -> bool> {
    let retry_at = std::cell::Cell::new(None::<Instant>);
    Box::new(move || {
        if retry_at.get().is_none_or(|at| Instant::now() >= at) {
            // SAFETY: no handles are passed (count 0), as the documentation allows.
            if unsafe { wait(0, std::ptr::null(), COMPOSITOR_CLOCK_TIMEOUT_MS) } == WAIT_OBJECT_0 {
                retry_at.set(None);
                return true;
            }
            log::debug!("vsync: the compositor clock did not tick, DwmFlush for now");
            retry_at.set(Some(Instant::now() + COMPOSITOR_CLOCK_RETRY));
        }
        unsafe { DwmFlush().is_ok() }
    })
}

impl VSyncProvider {
    pub(crate) fn new() -> Self {
        let interval = get_dwm_interval()
            .context("Failed to get DWM interval")
            .log_err()
            .unwrap_or(DEFAULT_VSYNC_INTERVAL);
        let f: Box<dyn Fn() -> bool> = match compositor_clock() {
            Some(wait) => {
                log::info!("vsync: compositor clock");
                compositor_clock_or_flush(wait)
            }
            None => {
                log::info!("vsync: DwmFlush");
                Box::new(|| unsafe { DwmFlush().is_ok() })
            }
        };
        Self { interval, f }
    }

    /// The refresh period DWM reported when the thread started (the primary monitor's).
    pub(crate) fn interval(&self) -> Duration {
        self.interval
    }

    /// Waits for the next tick. `after_idle`: the thread just woke from its idle sleep, where an early return is
    /// expected (the clock was not being waited on) and is taken as the tick, so a frame after idle is not held back
    /// a whole period.
    pub(crate) fn wait_for_vsync(&self, after_idle: bool) -> FrameRequestSource {
        let vsync_start = Instant::now();
        let wait_succeeded = (self.f)();
        let elapsed = vsync_start.elapsed();
        // DwmFlush and DCompositionWaitForCompositorClock returns very early
        // instead of waiting until vblank when the monitor goes to sleep or is
        // unplugged (nothing to present due to desktop occlusion). We use 1ms as
        // a threshold for the duration of the wait functions and fallback to
        // Sleep() if it returns before that.
        if !wait_succeeded || (elapsed < VSYNC_INTERVAL_THRESHOLD && !after_idle) {
            log::trace!("VSyncProvider::wait_for_vsync() took less time than expected");
            std::thread::sleep(self.interval);
            FrameRequestSource::LocalSchedule
        } else {
            FrameRequestSource::NativeCallback
        }
    }
}

fn get_dwm_interval() -> Result<Duration> {
    let mut timing_info = DWM_TIMING_INFO {
        cbSize: std::mem::size_of::<DWM_TIMING_INFO>() as u32,
        ..Default::default()
    };
    unsafe { DwmGetCompositionTimingInfo(HWND::default(), &mut timing_info) }?;
    let interval = retrieve_duration(timing_info.qpcRefreshPeriod, *QPC_TICKS_PER_SECOND);
    // Check for interval values that are impossibly low. A 29 microsecond
    // interval was seen (from a qpcRefreshPeriod of 60).
    if interval < VSYNC_INTERVAL_THRESHOLD {
        Ok(retrieve_duration(
            timing_info.rateRefresh.uiDenominator as u64,
            timing_info.rateRefresh.uiNumerator as u64,
        ))
    } else {
        Ok(interval)
    }
}

#[inline]
fn retrieve_duration(counts: u64, ticks_per_second: u64) -> Duration {
    let ticks_per_microsecond = ticks_per_second / 1_000_000;
    Duration::from_micros(counts / ticks_per_microsecond)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn successful_compositor_wait_reports_native_callback() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                true
            }),
        };

        assert_eq!(
            provider.wait_for_vsync(false),
            FrameRequestSource::NativeCallback
        );
    }

    #[test]
    fn failed_compositor_wait_reports_local_schedule_even_after_threshold() {
        let provider = VSyncProvider {
            interval: Duration::ZERO,
            f: Box::new(|| {
                std::thread::sleep(VSYNC_INTERVAL_THRESHOLD * 2);
                false
            }),
        };

        assert_eq!(
            provider.wait_for_vsync(false),
            FrameRequestSource::LocalSchedule
        );
    }

    #[test]
    fn an_early_return_right_after_idle_is_the_tick() {
        let provider = VSyncProvider {
            interval: Duration::from_secs(5),
            f: Box::new(|| true),
        };
        let started = Instant::now();
        assert_eq!(
            provider.wait_for_vsync(true),
            FrameRequestSource::NativeCallback
        );
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn the_compositor_clock_ticks_when_the_system_has_one() {
        // Only Windows 11 has the export; elsewhere there is nothing to wait on and DwmFlush is used.
        let Some(wait) = compositor_clock() else {
            return;
        };
        // SAFETY: no handles, as above.
        let result = unsafe { wait(0, std::ptr::null(), 1_000) };
        // A session without a display (a service) times out instead of ticking.
        assert!(result == WAIT_OBJECT_0 || result == 0x102, "{result:#x}");
    }
}
