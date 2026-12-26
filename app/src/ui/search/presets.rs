//! Locally saved queries, scoped to an account and the current search context.

use super::{Root, color};
use gpui::{AnyElement, Context, IntoElement, SharedString, div, prelude::*, px};

const LIMIT: usize = 5;
const MAX_QUERY_BYTES: usize = 512;

fn can_save(query: &str) -> bool {
    !query.trim().is_empty()
        && query.len() <= MAX_QUERY_BYTES
        && !super::super::content_warning::looks_like_discord_token(query)
}

fn load(key: &str) -> Vec<String> {
    crate::storage::get(key)
        .and_then(|value| serde_json::from_value::<Vec<String>>(value).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|query| can_save(query))
        .take(LIMIT)
        .collect()
}

impl Root {
    fn search_presets_key(&self) -> Option<String> {
        if !crate::plugin_on!("SavedSearchPresets") {
            return None;
        }
        let account = self.stores.current_user.as_ref()?.id;
        let scope = if let Some(guild) = self.guild {
            format!("guild.{guild}")
        } else if self.search_all_dms() {
            "all-dms".to_owned()
        } else {
            format!("dm.{}", self.channel?)
        };
        Some(format!("search.presets.{account}.{scope}"))
    }

    pub(super) fn search_preset_toggle(
        &self,
        query: &str,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let key = self.search_presets_key()?;
        if !can_save(query) {
            return None;
        }
        let query = query.to_owned();
        let saved = load(&key).contains(&query);
        Some(
            div()
                .id("search-preset-toggle")
                .mx(px(16.))
                .mb(px(4.))
                .px(px(8.))
                .py(px(4.))
                .rounded(px(6.))
                .cursor_pointer()
                .text_size(px(13.))
                .text_color(color("--text-link"))
                .hover(|style| style.bg(color("--interactive-background-hover")))
                .child(if saved { "Remove saved search" } else { "Save this search" })
                .on_click(cx.listener(move |this, _, _, cx| {
                    if this.search_presets_key().as_deref() != Some(key.as_str()) {
                        return;
                    }
                    let mut queries = load(&key);
                    if let Some(index) = queries.iter().position(|item| item == &query) {
                        queries.remove(index);
                    } else {
                        queries.insert(0, query.clone());
                        queries.truncate(LIMIT);
                    }
                    if queries.is_empty() {
                        crate::storage::remove(&key);
                    } else {
                        crate::storage::set(&key, serde_json::json!(queries));
                    }
                    cx.notify();
                }))
                .into_any_element(),
        )
    }

    pub(super) fn search_preset_rows(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let key = self.search_presets_key()?;
        let queries = load(&key);
        if queries.is_empty() {
            return None;
        }
        Some(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .px(px(8.))
                        .py(px(4.))
                        .text_size(px(12.))
                        .text_color(color("--text-subtle"))
                        .child("Saved searches"),
                )
                .children(queries.into_iter().enumerate().map(|(index, query)| {
                    let preview: String = query.chars().take(52).collect();
                    let label = if preview.len() < query.len() {
                        format!("{preview}…")
                    } else {
                        preview
                    };
                    let key = key.clone();
                    div()
                        .id(SharedString::from(format!("search-preset-{index}")))
                        .px(px(8.))
                        .py(px(4.))
                        .rounded(px(6.))
                        .cursor_pointer()
                        .text_size(px(13.))
                        .text_color(color("--text-strong"))
                        .hover(|style| style.bg(color("--interactive-background-hover")))
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.search_presets_key().as_deref() != Some(key.as_str()) {
                                return;
                            }
                            if let Some(field) = this.search.as_ref().map(|search| search.field.clone()) {
                                field.update(cx, |editor, _| editor.set_text(&query));
                                this.refresh_search_tokens(&field, cx);
                                this.run_search(query.clone(), cx);
                            }
                        }))
                }))
                .into_any_element(),
        )
    }
}
