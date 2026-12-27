//! SendTimestamps' chat bar button and Timestamp Picker (Vencord `src/plugins/sendTimestamps`, GPL-3.0-or-later). Not
//! part of the pinned client; the backticked-time shortcut is in `plugins/outgoing_text.rs`.
//!
//! The button (the calendar glyph at 1.2 times, tooltip "Insert Timestamp") opens the picker: a date and time field
//! (`datetime-local`, typed here as `YYYY-MM-DD HH:MM`; empty or unreadable is now), "Format" over a three-column grid
//! of the nine formats (`R t T d s S D f F`), each drawn as the stamp it makes, the chosen one primary (`f` at first),
//! and "Raw Markdown:" with the `<t:unix:format>` it makes. Copy puts it on the clipboard with "Copied to clipboard!";
//! Insert puts it and a space in the message box and closes the picker.

use super::super::modal::{self, Spec, Tone, button};
use super::super::tooltip::{Side, Tip};
use super::super::{Root, color};
use crate::editor::Editor;
use chrono::{Local, NaiveDateTime, TimeZone};
use gpui::{
    AnyElement, AppContext as _, ClipboardItem, Context, Entity, FontWeight, InteractiveElement,
    IntoElement, ParentElement, SharedString, StatefulInteractiveElement, Styled, div, px, svg,
};
use std::cell::RefCell;

/// `Formats`, in their order.
pub(super) const FORMATS: [char; 9] = ['R', 't', 'T', 'd', 's', 'S', 'D', 'f', 'F'];

struct Picker {
    input: Entity<Editor>,
    format: char,
}

thread_local! {
    static PICKER: RefCell<Option<Picker>> = const { RefCell::new(None) };
}

/// `new Date(value).getTime() || Date.now()`, in seconds: the typed local date and time, or now.
pub(super) fn time_of(typed: &str, now: i64) -> i64 {
    let typed = typed.trim().replace('T', " ");
    ["%Y-%m-%d %H:%M", "%Y-%m-%d %H:%M:%S"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(&typed, format).ok())
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map_or(now, |at| at.timestamp())
}

fn extended_time(text: &str, now: i64) -> Option<i64> {
    use chrono::{FixedOffset, NaiveTime, Utc};

    let text = text.trim();
    let duration = text.strip_prefix("in ").unwrap_or(text);
    let digits = duration.bytes().take_while(u8::is_ascii_digit).count();
    if let Ok(amount) = duration[..digits].parse::<i64>() {
        let scale = match duration[digits..].trim().to_ascii_lowercase().as_str() {
            "s" | "sec" | "second" | "seconds" => Some(1),
            "m" | "min" | "minute" | "minutes" => Some(60),
            "h" | "hr" | "hour" | "hours" => Some(3600),
            "d" | "day" | "days" => Some(86400),
            "w" | "week" | "weeks" => Some(604800),
            _ => None,
        };
        if let Some(scale) = scale {
            let at = now.checked_add(amount.checked_mul(scale)?)?;
            return chrono::DateTime::<Utc>::from_timestamp(at, 0).map(|at| at.timestamp());
        }
    }
    if let Ok(at) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(at.timestamp());
    }

    let (first, second) = text.split_once(' ')?;
    let (zone, clock) = if first.starts_with("UTC") || first.starts_with("GMT") {
        (first, second)
    } else {
        (second, first)
    };
    let raw_offset = zone
        .strip_prefix("UTC")
        .or_else(|| zone.strip_prefix("GMT"))?;
    let seconds = if raw_offset.is_empty() {
        0
    } else {
        let sign = match raw_offset.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let raw = &raw_offset[1..];
        let (hours, minutes) = raw.split_once(':').unwrap_or((raw, "0"));
        let (hours, minutes) = (hours.parse::<i32>().ok()?, minutes.parse::<i32>().ok()?);
        if !(0..=23).contains(&hours) || !(0..=59).contains(&minutes) {
            return None;
        }
        sign * (hours * 3600 + minutes * 60)
    };
    let offset = FixedOffset::east_opt(seconds)?;
    let clock = ["%H:%M", "%H%M", "%H:%M:%S"]
        .iter()
        .find_map(|format| NaiveTime::parse_from_str(clock.trim(), format).ok())?;
    let local_now = chrono::DateTime::<Utc>::from_timestamp(now, 0)?.with_timezone(&offset);
    let today = offset
        .from_local_datetime(&local_now.date_naive().and_time(clock))
        .single()?;
    Some(if today.timestamp() < now {
        today.timestamp().checked_add(86400)?
    } else {
        today.timestamp()
    })
}

/// Timestamp markup.
pub(super) fn markdown(time: i64, format: char) -> String {
    format!("<t:{time}:{format}>")
}

fn on() -> bool {
    crate::plugin_on!("SendTimestamps") || crate::plugin_on!("BetterTimeMention")
}

impl Root {
    /// The chat bar button, while the plugin is on.
    pub(in crate::ui) fn send_timestamps_button(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !on() {
            return None;
        }
        let button = div()
            .id("send-timestamps-button")
            .size(px(32.))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .rounded(px(8.))
            .text_color(color("--interactive-text-default"))
            .hover(|style| {
                style
                    .text_color(color("--interactive-text-active"))
                    .bg(color("--interactive-background-selected"))
            })
            .child(
                svg()
                    .path("icons/plugin_send_timestamp.svg")
                    .size(px(24.))
                    .flex_none(),
            )
            .on_click(cx.listener(|this, _, _, cx| this.send_timestamps_open(cx)));
        Some(
            self.with_tip(
                "send-timestamps",
                Tip::text("Insert Timestamp", Side::Top),
                button,
                cx,
            )
            .into_any_element(),
        )
    }

    fn send_timestamps_open(&mut self, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            let mut editor = Editor::new(super::super::editor_style(), cx);
            editor.set_single_line(true);
            let hint = if crate::plugin_on!("BetterTimeMention") {
                "30m, 2 hours, UTC 18:30, or YYYY-MM-DD HH:MM"
            } else {
                "YYYY-MM-DD HH:MM"
            };
            editor.set_placeholder(hint.to_owned());
            editor
        });
        PICKER.with(|picker| *picker.borrow_mut() = Some(Picker { input, format: 'f' }));
        cx.notify();
    }

    /// The Timestamp Picker while it is open.
    pub(in crate::ui) fn send_timestamps_modal(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let (input, chosen) = PICKER.with(|picker| {
            picker
                .borrow()
                .as_ref()
                .map(|picker| (picker.input.clone(), picker.format))
        })?;
        if !on() {
            return None;
        }
        let text = input.read(cx).text();
        let now = chrono::Utc::now().timestamp();
        let time = if crate::plugin_on!("BetterTimeMention") {
            extended_time(text, now).unwrap_or_else(|| time_of(text, now))
        } else {
            time_of(text, now)
        };
        let formatted = markdown(time, chosen);
        let grid = div()
            .flex()
            .flex_wrap()
            .gap(px(8.))
            .children(FORMATS.iter().map(|format| {
                let format = *format;
                let primary = format == chosen;
                div()
                    .id(SharedString::from(format!(
                        "send-timestamps-format-{format}"
                    )))
                    .w(px(130.))
                    .h(px(32.))
                    .px(px(8.))
                    .rounded(px(8.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .overflow_hidden()
                    .cursor_pointer()
                    .text_size(px(14.))
                    .bg(color(if primary {
                        "--control-primary-background-default"
                    } else {
                        "--control-secondary-background-default"
                    }))
                    .text_color(color(if primary {
                        "--control-primary-text-default"
                    } else {
                        "--control-secondary-text-default"
                    }))
                    .child(super::super::format_timestamp(time, format))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        PICKER.with(|picker| {
                            if let Some(picker) = picker.borrow_mut().as_mut() {
                                picker.format = format;
                            }
                        });
                        cx.notify();
                    }))
            }));
        let body = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(
                div()
                    .h(px(40.))
                    .rounded(px(8.))
                    .border_1()
                    .border_color(color("--input-border-default"))
                    .bg(color("--input-background-default"))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .child(div().flex_1().min_w(px(0.)).child(input)),
            )
            .child(
                div()
                    .text_size(px(16.))
                    .font_weight(FontWeight(600.))
                    .text_color(color("--text-strong"))
                    .child("Format"),
            )
            .child(grid)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.))
                    .text_size(px(16.))
                    .font_weight(FontWeight(600.))
                    .text_color(color("--text-strong"))
                    .child("Raw Markdown:")
                    .child(
                        div()
                            .px(px(4.))
                            .rounded(px(4.))
                            .bg(color("--background-code"))
                            .text_size(px(14.))
                            .font_family(super::super::MONO)
                            .child(formatted.clone()),
                    ),
            )
            .into_any_element();
        let copy = formatted.clone();
        let insert = formatted;
        Some(modal::render(
            Spec {
                id: "send-timestamps-picker",
                title: "Timestamp Picker".into(),
                subtitle: None,
                body: Some(body),
                buttons: vec![
                    button(
                        "send-timestamps-copy",
                        "Copy",
                        Tone::Secondary,
                        move |this, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                            this.put_app_toast("Copied to clipboard!".to_owned(), true, cx);
                        },
                    ),
                    button(
                        "send-timestamps-insert",
                        "Insert",
                        Tone::Primary,
                        move |this, _, cx| {
                            let text = format!("{insert} ");
                            this.composer
                                .update(cx, |composer, cx| composer.insert(&text, cx));
                            PICKER.with(|picker| *picker.borrow_mut() = None);
                            cx.notify();
                        },
                    ),
                ],
                close: Box::new(|_, _, cx| {
                    PICKER.with(|picker| *picker.borrow_mut() = None);
                    cx.notify();
                }),
            },
            cx,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extended_input_resolves_durations_and_offsets() {
        assert_eq!(extended_time("in 2 hours", 0), Some(7200));
        assert_eq!(extended_time("24m", 0), Some(1440));
        assert_eq!(extended_time("UTC 02:45", 0), Some(9900));
        assert_eq!(extended_time("0300 GMT+2", 0), Some(3600));
        assert_eq!(extended_time("GMT+4:90 03:00", 0), None);
        assert_eq!(extended_time("UTC 02:45", 10000), Some(96300));
    }

    #[test]
    fn the_typed_time_or_now_makes_the_markdown() {
        let at = Local
            .with_ymd_and_hms(2026, 11, 28, 17, 59, 0)
            .unwrap()
            .timestamp();
        assert_eq!(time_of("2026-11-28 17:59", 5), at);
        assert_eq!(time_of("2026-11-28T17:59", 5), at);
        assert_eq!(time_of("", 5), 5);
        assert_eq!(time_of("tomorrow", 5), 5);
        assert_eq!(markdown(at, 'R'), format!("<t:{at}:R>"));
        assert_eq!(FORMATS.len(), 9);
    }
}
