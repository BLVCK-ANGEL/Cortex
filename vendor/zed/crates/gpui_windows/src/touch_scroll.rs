//! Scrolling with a finger on a touchscreen.
//!
//! Windows tells a tap, a long press, a pan and a drag apart by itself and sends mouse messages for all but the pan.
//! When a finger goes down (`WM_GESTURENOTIFY`) the window says which ways a pan may go from there; a movement it did
//! not ask for stays a mouse drag. A pan, with the inertia after it, arrives as `WM_GESTURE` messages and never as
//! mouse messages, so it cannot click, select or drag.

use gpui::{Modifiers, Point, ScrollDelta, ScrollEvent, ScrollSource, Size, TouchPan, TouchPhase};
use windows::Win32::UI::Input::Touch::{GESTURECONFIG, GID_PAN};

use crate::logical_point;

// `WinUser.h` values the `windows` crate leaves out.
const GF_BEGIN: u32 = 0x1;
const GF_END: u32 = 0x4;
const GC_PAN: u32 = 0x1;
const GC_PAN_WITH_SINGLE_FINGER_VERTICALLY: u32 = 0x2;
const GC_PAN_WITH_SINGLE_FINGER_HORIZONTALLY: u32 = 0x4;
const GC_PAN_WITH_GUTTER: u32 = 0x8;
const GC_PAN_WITH_INERTIA: u32 = 0x10;

/// The pan settings for a finger that went down where `pan` applies. `None` (a title bar or a border) names no
/// setting, which puts back the system's own.
pub(crate) fn pan_config(pan: Option<TouchPan>) -> GESTURECONFIG {
    let mut config = GESTURECONFIG {
        dwID: GID_PAN,
        dwWant: 0,
        dwBlock: 0,
    };
    let Some(pan) = pan else {
        return config;
    };
    config.dwWant = GC_PAN | GC_PAN_WITH_GUTTER | GC_PAN_WITH_INERTIA;
    for (wanted, flag) in [
        (pan.vertical, GC_PAN_WITH_SINGLE_FINGER_VERTICALLY),
        (pan.horizontal, GC_PAN_WITH_SINGLE_FINGER_HORIZONTALLY),
    ] {
        if wanted {
            config.dwWant |= flag;
        } else {
            config.dwBlock |= flag;
        }
    }
    config
}

/// Whether a point of the client area is content: inside it, and below the strip along its top edge (`top_border`
/// pixels) that resizes a window without a system title bar.
pub(crate) fn is_content(at: Point<i32>, client: Size<i32>, top_border: Option<i32>) -> bool {
    (0..client.width).contains(&at.x)
        && (0..client.height).contains(&at.y)
        && top_border.is_none_or(|border| at.y > border)
}

/// One step of a finger's scroll, in physical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ScrollStep {
    /// Where the finger went down, in the client area.
    pub(crate) start: Point<i32>,
    pub(crate) delta: Point<i32>,
    pub(crate) phase: TouchPhase,
}

impl ScrollStep {
    pub(crate) fn event(self, scale_factor: f32, modifiers: Modifiers) -> ScrollEvent {
        let logical = |at: Point<i32>| logical_point(at.x as f32, at.y as f32, scale_factor);
        ScrollEvent {
            position: logical(self.start),
            delta: ScrollDelta::Pixels(logical(self.delta)),
            modifiers,
            touch_phase: self.phase,
            source: ScrollSource::Touch,
        }
    }
}

/// Turns the pan messages of one finger into scroll steps that all stay at the place where it went down.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct TouchScroll {
    /// Where the finger went down, in the client area; `None` where a pan is not the window's to handle.
    start: Option<Point<i32>>,
    /// The screen position scrolled to so far, while a pan or its inertia runs.
    reached: Option<Point<i32>>,
}

impl TouchScroll {
    /// A finger went down. Returns the end of a scroll that was still running, inertia included.
    pub(crate) fn contact(&mut self, start: Option<Point<i32>>) -> Option<ScrollStep> {
        let running = self.start.filter(|_| self.reached.is_some());
        *self = Self {
            start,
            reached: None,
        };
        running.map(|start| ScrollStep {
            start,
            delta: Point::default(),
            phase: TouchPhase::Ended,
        })
    }

    /// A pan message with its `GF_*` flags and screen position. `None` leaves the message to the system.
    pub(crate) fn pan(&mut self, flags: u32, at: Point<i32>) -> Option<ScrollStep> {
        let start = self.start?;
        let from = self.reached.filter(|_| flags & GF_BEGIN == 0);
        let ended = flags & GF_END != 0;
        self.reached = (!ended).then_some(at);
        Some(ScrollStep {
            start,
            delta: at - from.unwrap_or(at),
            phase: match from {
                _ if ended => TouchPhase::Ended,
                Some(_) => TouchPhase::Moved,
                None => TouchPhase::Started,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{point, px, size};

    const GF_INERTIA: u32 = 0x2;

    fn step(start: (i32, i32), delta: (i32, i32), phase: TouchPhase) -> Option<ScrollStep> {
        Some(ScrollStep {
            start: point(start.0, start.1),
            delta: point(delta.0, delta.1),
            phase,
        })
    }

    #[test]
    fn a_pan_and_its_inertia_stay_where_the_finger_went_down() {
        let mut scroll = TouchScroll::default();
        assert_eq!(scroll.contact(Some(point(40, 300))), None);
        // Screen positions: the window sits at (1000, 500), the pan is recognized 12 px after the contact.
        assert_eq!(
            scroll.pan(GF_BEGIN, point(1040, 788)),
            step((40, 300), (0, 0), TouchPhase::Started)
        );
        assert_eq!(
            scroll.pan(0, point(1041, 760)),
            step((40, 300), (1, -28), TouchPhase::Moved)
        );
        assert_eq!(
            scroll.pan(GF_INERTIA, point(1041, 700)),
            step((40, 300), (0, -60), TouchPhase::Moved)
        );
        assert_eq!(
            scroll.pan(GF_INERTIA | GF_END, point(1041, 695)),
            step((40, 300), (0, -5), TouchPhase::Ended)
        );
        // The end was sent once.
        assert_eq!(scroll.contact(Some(point(1, 1))), None);
    }

    #[test]
    fn a_second_touch_ends_the_inertia_and_scrolls_from_its_own_place() {
        let mut scroll = TouchScroll::default();
        scroll.contact(Some(point(40, 300)));
        scroll.pan(GF_BEGIN, point(40, 300));
        scroll.pan(GF_INERTIA, point(40, 200));
        assert_eq!(
            scroll.contact(Some(point(500, 90))),
            step((40, 300), (0, 0), TouchPhase::Ended)
        );
        // No jump from the first finger's place to the second's, even without `GF_BEGIN`.
        assert_eq!(
            scroll.pan(0, point(500, 80)),
            step((500, 90), (0, 0), TouchPhase::Started)
        );
    }

    #[test]
    fn a_step_is_scaled_to_logical_pixels() {
        let step = step((300, 150), (6, -45), TouchPhase::Moved).expect("a step");
        let event = step.event(1.5, Modifiers::default());
        assert_eq!(event.position, point(px(200.), px(100.)));
        assert_eq!(event.delta.pixel_delta(px(1.)), point(px(4.), px(-30.)));
        assert_eq!(event.touch_phase, TouchPhase::Moved);
        assert_eq!(event.source, ScrollSource::Touch);
    }

    #[test]
    fn a_tap_scrolls_nothing() {
        let mut scroll = TouchScroll::default();
        assert_eq!(scroll.contact(Some(point(5, 50))), None);
        assert_eq!(scroll.contact(Some(point(5, 50))), None);
    }

    #[test]
    fn a_pan_from_a_title_bar_or_a_border_is_left_to_the_system() {
        let mut scroll = TouchScroll::default();
        scroll.contact(None);
        assert_eq!(scroll.pan(GF_BEGIN, point(5, 5)), None);
        assert_eq!(scroll.pan(GF_END, point(5, 50)), None);

        let client = size(800, 600);
        assert!(is_content(point(0, 9), client, Some(8)));
        assert!(!is_content(point(0, 8), client, Some(8)));
        assert!(is_content(point(0, 0), client, None));
        for outside in [point(-1, 50), point(800, 50), point(50, -1), point(50, 600)] {
            assert!(!is_content(outside, client, None));
        }
    }

    #[test]
    fn only_the_ways_that_scroll_are_asked_for() {
        let config = |vertical, horizontal| {
            let config = pan_config(Some(TouchPan {
                vertical,
                horizontal,
            }));
            assert_eq!(config.dwID, GID_PAN);
            (config.dwWant, config.dwBlock)
        };
        let always = GC_PAN | GC_PAN_WITH_GUTTER | GC_PAN_WITH_INERTIA;
        let (down, across) = (
            GC_PAN_WITH_SINGLE_FINGER_VERTICALLY,
            GC_PAN_WITH_SINGLE_FINGER_HORIZONTALLY,
        );
        assert_eq!(config(true, true), (always | down | across, 0));
        assert_eq!(config(true, false), (always | down, across));
        // A slider: one finger never pans, so its drag reaches the window as a mouse drag.
        assert_eq!(config(false, false), (always, down | across));

        let system = pan_config(None);
        assert_eq!((system.dwWant, system.dwBlock), (0, 0));
    }
}
