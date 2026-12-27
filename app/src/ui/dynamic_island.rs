use super::{Root, color};
use crate::net::Request;
use crate::spotify::{Command, Operation};
use gpui::{AnyElement, Context, SharedString, div, prelude::*, px};

impl Root {
    pub(super) fn dynamic_island(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !crate::plugin_on!("IllegalcordDynamicIsland") || self.settings.is_some() {
            return None;
        }
        let stream = self.own_stream_elapsed();
        let call = self.call.as_ref().is_some_and(|call| call.connected);
        let spotify = self
            .stores
            .spotify
            .snapshot()
            .cloned()
            .filter(|snap| snap.track.is_some());
        let alert = self
            .dynamic_island_alert
            .is_some_and(|at| at.elapsed().as_secs() < 5);
        if !call && stream.is_none() && spotify.is_none() && !alert {
            return None;
        }

        let button = |id: &'static str, label: &'static str| {
            div()
                .id(id)
                .px(px(9.))
                .py(px(4.))
                .rounded(px(12.))
                .cursor_pointer()
                .hover(|style| style.bg(color("--interactive-background-hover")))
                .child(label)
        };
        let mut controls = div()
            .id("cortex-dynamic-island")
            .occlude()
            .flex()
            .items_center()
            .gap(px(6.))
            .px(px(10.))
            .py(px(4.))
            .max_w(px(540.))
            .rounded(px(18.))
            .border_1()
            .border_color(color("--border-subtle"))
            .bg(color("--background-surface-higher"))
            .text_color(color("--text-strong"))
            .text_size(px(12.));

        if let Some(snapshot) = spotify {
            let label = if self.streamer_hides_personal() {
                "Spotify".to_owned()
            } else {
                snapshot
                    .track
                    .as_ref()
                    .map_or_else(|| "Spotify".to_owned(), |track| track.name.clone())
            };
            controls = controls
                .child(
                    div()
                        .max_w(px(170.))
                        .truncate()
                        .child(SharedString::from(label)),
                )
                .child(
                    button(
                        "island-spotify-toggle",
                        if snapshot.is_playing { "Pause" } else { "Play" },
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        let account = snapshot.account_id.clone();
                        let device = snapshot.device_id.clone();
                        let operation = if snapshot.is_playing {
                            Operation::Pause { account, device }
                        } else {
                            Operation::Resume { account, device }
                        };
                        let _ = this.requests.send(Request::Spotify(Command::Perform {
                            request: 0,
                            operation,
                        }));
                    })),
                );
        }
        if call {
            controls = controls
                .child(
                    button(
                        "island-mute",
                        if self.self_mute || self.self_deaf {
                            "Unmute"
                        } else {
                            "Mute"
                        },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_self_mute(cx))),
                )
                .child(
                    button(
                        "island-deafen",
                        if self.self_deaf { "Undeafen" } else { "Deafen" },
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_self_deaf(cx))),
                );
        }
        if let Some(elapsed) = stream {
            let seconds = elapsed.as_secs();
            controls = controls
                .child(format!("Live {}:{:02}", seconds / 60, seconds % 60))
                .child(
                    button("island-stop-sharing", "Stop sharing")
                        .on_click(cx.listener(|this, _, _, cx| this.stream_stop(cx))),
                );
        }
        if alert {
            controls = controls.child("Screen share started");
        }
        Some(
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(px(42.))
                .flex()
                .justify_center()
                .child(controls)
                .into_any_element(),
        )
    }
}
