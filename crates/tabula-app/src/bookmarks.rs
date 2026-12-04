//! Bookmarks tool tab: saved queries with folder and tags, searchable;
//! insert or run one in the active console. Ctrl+D bookmarks the current
//! statement.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme as _, Sizable as _, StyledExt as _, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_config::{BookmarkStore, QueryBookmark};

use crate::tools::ToolEvent;

/// Load the store; a damaged file is reported (and left untouched).
pub fn load() -> Result<BookmarkStore, String> {
    BookmarkStore::load(&BookmarkStore::default_path()).map_err(|e| e.to_string())
}

/// Add (or replace, by name) a bookmark and save. Refuses to write over a
/// file that could not be read.
pub fn add(bookmark: QueryBookmark) -> Result<(), String> {
    let mut store = load()?;
    match store.bookmarks.iter_mut().find(|b| b.name == bookmark.name) {
        Some(existing) => {
            let id = existing.id.clone();
            *existing = QueryBookmark { id, ..bookmark };
        }
        None => store.bookmarks.push(bookmark),
    }
    store
        .save(&BookmarkStore::default_path())
        .map_err(|e| e.to_string())
}

/// Split "a, b ,c" into tags.
pub fn parse_tags(text: &str) -> Vec<String> {
    text.split(',')
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty())
        .collect()
}

pub struct BookmarksPanel {
    search: Entity<InputState>,
    store: BookmarkStore,
    error: Option<String>,
    _subscription: Subscription,
}

impl EventEmitter<ToolEvent> for BookmarksPanel {}

impl BookmarksPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let search =
            cx.new(|cx| InputState::new(window, cx).placeholder("Search name, tag or SQL…"));
        let subscription = cx.subscribe(&search, |_, _, e: &InputEvent, cx| {
            if let InputEvent::Change = e {
                cx.notify();
            }
        });
        let mut this = Self {
            search,
            store: BookmarkStore::default(),
            error: None,
            _subscription: subscription,
        };
        this.reload(cx);
        this
    }

    pub fn reload(&mut self, cx: &mut Context<Self>) {
        match load() {
            Ok(store) => {
                self.store = store;
                self.error = None;
            }
            Err(e) => self.error = Some(e),
        }
        cx.notify();
    }

    fn delete(&mut self, id: &str, cx: &mut Context<Self>) {
        if self.error.is_some() {
            return; // never write over a file we could not read
        }
        self.store.bookmarks.retain(|b| b.id != id);
        if let Err(e) = self.store.save(&BookmarkStore::default_path()) {
            self.error = Some(e.to_string());
        }
        cx.notify();
    }
}

impl Render for BookmarksPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let query = self.search.read(cx).value().to_string();
        let mut found: Vec<QueryBookmark> =
            self.store.search(&query).into_iter().cloned().collect();
        found.sort_by(|a, b| (&a.folder, &a.name).cmp(&(&b.folder, &b.name)));
        let empty = found.is_empty();
        let mut last_folder: Option<Option<String>> = None;
        let mut items: Vec<AnyElement> = Vec::new();
        for (i, b) in found.into_iter().enumerate() {
            if last_folder.as_ref() != Some(&b.folder) {
                last_folder = Some(b.folder.clone());
                items.push(
                    div()
                        .pt_2()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(
                            b.folder
                                .clone()
                                .unwrap_or_else(|| "(no folder)".into())
                                .to_uppercase(),
                        )
                        .into_any_element(),
                );
            }
            let (sql_insert, sql_run, id) = (b.sql.clone(), b.sql.clone(), b.id.clone());
            let preview: String = b.sql.split_whitespace().collect::<Vec<_>>().join(" ");
            items.push(
                h_flex()
                    .id(("bookmark", i))
                    .gap_3()
                    .p_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_sm().font_semibold().child(b.name.clone()))
                                    .children(b.tags.iter().map(|t| {
                                        div()
                                            .px_1()
                                            .rounded_sm()
                                            .text_xs()
                                            .bg(theme.secondary)
                                            .child(t.clone())
                                    })),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .truncate()
                                    .text_color(theme.muted_foreground)
                                    .font_family(theme.mono_font_family.clone())
                                    .child(preview),
                            ),
                    )
                    .child(
                        Button::new(("bm-insert", i))
                            .small()
                            .ghost()
                            .label("Insert")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ToolEvent::OpenInConsole {
                                    title: None,
                                    sql: sql_insert.clone(),
                                    run: false,
                                })
                            })),
                    )
                    .child(
                        Button::new(("bm-run", i))
                            .small()
                            .label("Run")
                            .on_click(cx.listener(move |_, _, _, cx| {
                                cx.emit(ToolEvent::OpenInConsole {
                                    title: None,
                                    sql: sql_run.clone(),
                                    run: true,
                                })
                            })),
                    )
                    .child(
                        Button::new(("bm-delete", i))
                            .small()
                            .ghost()
                            .label("Delete")
                            .on_click(cx.listener(move |this, _, _, cx| this.delete(&id, cx))),
                    )
                    .into_any_element(),
            );
        }
        v_flex()
            .size_full()
            .p_3()
            .gap_2()
            .child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.search).small().cleanable(true)))
                    .child(
                        Button::new("bm-reload")
                            .small()
                            .ghost()
                            .label("Reload")
                            .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
                    ),
            )
            .when_some(self.error.clone(), |el, e| {
                el.child(div().text_sm().text_color(theme.danger).child(format!(
                    "Bookmarks file could not be read (left unchanged, a .bak copy was made): {e}"
                )))
            })
            .child(
                v_flex()
                    .id("bookmark-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .gap_1()
                    .children(items)
                    .when(empty && self.error.is_none(), |el| {
                        el.child(div().text_sm().text_color(theme.muted_foreground).child(
                            "No bookmarks yet. In a console, press Ctrl+D to bookmark the current statement.",
                        ))
                    }),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::parse_tags;

    #[test]
    fn tags_are_trimmed() {
        assert_eq!(parse_tags(" a, b ,, c "), ["a", "b", "c"]);
        assert!(parse_tags("  ").is_empty());
    }
}
