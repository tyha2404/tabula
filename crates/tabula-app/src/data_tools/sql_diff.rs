//! SQL Diff tool tab: compare two SQL texts (taken from open consoles or
//! pasted into the two editors) line by line, side by side, with added /
//! removed / changed lines highlighted and the changed parts of a changed
//! line marked.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Editor, EditorState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use similar::{Algorithm, ChangeTag, DiffOp, TextDiff, capture_diff_slices};

use crate::connection_manager::Choice;
use crate::tools::ToolEvent;
use crate::workspace::Workspace;

// ----- diff logic -------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineTag {
    Equal,
    /// Only on the left.
    Removed,
    /// Only on the right.
    Added,
    /// Replaced: a left line paired with a right line.
    Changed,
}

/// One row of the side-by-side view: line indices on each side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffRow {
    pub tag: LineTag,
    pub left: Option<usize>,
    pub right: Option<usize>,
}

fn normalize_line(line: &str) -> String {
    line.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Line diff of `left` and `right` (Myers). With `ignore_whitespace`, lines
/// are compared with surrounding whitespace removed and inner runs collapsed.
/// Removed lines directly followed by added lines are paired as `Changed`.
pub fn diff_lines(left: &[&str], right: &[&str], ignore_whitespace: bool) -> Vec<DiffRow> {
    let key = |l: &&str| {
        if ignore_whitespace {
            normalize_line(l)
        } else {
            (*l).to_owned()
        }
    };
    let a: Vec<String> = left.iter().map(key).collect();
    let b: Vec<String> = right.iter().map(key).collect();
    let ops = capture_diff_slices(Algorithm::Myers, &a, &b);
    let mut rows = Vec::new();
    let mut pending_del: Vec<usize> = Vec::new();
    let flush = |rows: &mut Vec<DiffRow>, dels: &mut Vec<usize>, ins: &[usize]| {
        let n = dels.len().max(ins.len());
        for k in 0..n {
            let (l, r) = (dels.get(k).copied(), ins.get(k).copied());
            let tag = match (l, r) {
                (Some(_), Some(_)) => LineTag::Changed,
                (Some(_), None) => LineTag::Removed,
                _ => LineTag::Added,
            };
            rows.push(DiffRow {
                tag,
                left: l,
                right: r,
            });
        }
        dels.clear();
    };
    for op in ops {
        match op {
            DiffOp::Equal {
                old_index,
                new_index,
                len,
            } => {
                flush(&mut rows, &mut pending_del, &[]);
                rows.extend((0..len).map(|k| DiffRow {
                    tag: LineTag::Equal,
                    left: Some(old_index + k),
                    right: Some(new_index + k),
                }));
            }
            DiffOp::Delete {
                old_index, old_len, ..
            } => pending_del.extend(old_index..old_index + old_len),
            DiffOp::Insert {
                new_index, new_len, ..
            } => {
                let ins: Vec<usize> = (new_index..new_index + new_len).collect();
                flush(&mut rows, &mut pending_del, &ins);
            }
            DiffOp::Replace {
                old_index,
                old_len,
                new_index,
                new_len,
            } => {
                pending_del.extend(old_index..old_index + old_len);
                let ins: Vec<usize> = (new_index..new_index + new_len).collect();
                flush(&mut rows, &mut pending_del, &ins);
            }
        }
    }
    flush(&mut rows, &mut pending_del, &[]);
    rows
}

/// The parts of two changed lines: `(text, differs)` segments for each side
/// (word level).
/// `(text, differs)` parts of a line.
pub type Segments = Vec<(String, bool)>;

pub fn inline_changes(left: &str, right: &str) -> (Segments, Segments) {
    let diff = TextDiff::from_words(left, right);
    let (mut l, mut r): (Segments, Segments) = (Vec::new(), Vec::new());
    let push = |v: &mut Vec<(String, bool)>, text: &str, differs: bool| match v.last_mut() {
        Some((t, d)) if *d == differs => t.push_str(text),
        _ => v.push((text.to_owned(), differs)),
    };
    for change in diff.iter_all_changes() {
        let text = change.value();
        match change.tag() {
            ChangeTag::Equal => {
                push(&mut l, text, false);
                push(&mut r, text, false);
            }
            ChangeTag::Delete => push(&mut l, text, true),
            ChangeTag::Insert => push(&mut r, text, true),
        }
    }
    (l, r)
}

/// Counts of `(added, removed, changed)` rows.
pub fn diff_stats(rows: &[DiffRow]) -> (usize, usize, usize) {
    rows.iter().fold((0, 0, 0), |(a, r, c), row| match row.tag {
        LineTag::Added => (a + 1, r, c),
        LineTag::Removed => (a, r + 1, c),
        LineTag::Changed => (a, r, c + 1),
        LineTag::Equal => (a, r, c),
    })
}

// ----- panel ------------------------------------------------------------------

/// Rows rendered at most (the counts cover everything).
const MAX_ROWS: usize = 5000;

/// Where a side's text comes from: `0` = typed / pasted, `i` = console `i - 1`.
type Pick = Entity<SelectState<Vec<Choice<usize>>>>;

pub struct SqlDiffPanel {
    workspace: WeakEntity<Workspace>,
    /// `(title, text)` of the consoles when the pickers were filled.
    consoles: Vec<(String, String)>,
    left_pick: Pick,
    right_pick: Pick,
    left: Entity<EditorState>,
    right: Entity<EditorState>,
    ignore_whitespace: bool,
    /// The compared texts and their diff.
    shown: Option<(Vec<String>, Vec<String>, Vec<DiffRow>)>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for SqlDiffPanel {}

impl SqlDiffPanel {
    pub fn new(
        workspace: WeakEntity<Workspace>,
        consoles: Vec<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let editor = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                EditorState::new(window, cx)
                    .line_number(true)
                    .soft_wrap(false)
                    .language("sql")
            })
        };
        let left = editor(window, cx);
        let right = editor(window, cx);
        let left_pick: Pick = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let right_pick: Pick = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        let subscriptions = [(left_pick.clone(), true), (right_pick.clone(), false)]
            .into_iter()
            .map(|(pick, is_left)| {
                cx.subscribe_in(
                    &pick,
                    window,
                    move |this, _, event: &SelectEvent<Vec<Choice<usize>>>, window, cx| {
                        if let SelectEvent::Confirm(Some(ix)) = event {
                            this.load(is_left, *ix, window, cx);
                        }
                    },
                )
            })
            .collect();
        let mut this = Self {
            workspace,
            consoles: Vec::new(),
            left_pick,
            right_pick,
            left,
            right,
            ignore_whitespace: false,
            shown: None,
            _subscriptions: subscriptions,
        };
        this.set_consoles(consoles, window, cx);
        // Start with the first two consoles when there are two.
        if this.consoles.len() >= 2 {
            this.select(true, 1, window, cx);
            this.select(false, 2, window, cx);
            this.compare(cx);
        }
        this
    }

    /// Re-read the workspace's consoles (not while the workspace is being
    /// updated, e.g. from the constructor).
    fn reload_consoles(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let consoles = self
            .workspace
            .upgrade()
            .map(|ws| ws.read(cx).console_sources(cx))
            .unwrap_or_default();
        self.set_consoles(consoles, window, cx);
    }

    fn set_consoles(
        &mut self,
        consoles: Vec<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.consoles = consoles;
        let mut items = vec![Choice::new(0usize, "Typed / pasted text")];
        for (i, (title, _)) in self.consoles.iter().enumerate() {
            items.push(Choice::new(i + 1, format!("Console: {title}")));
        }
        for pick in [&self.left_pick, &self.right_pick] {
            let keep = pick.read(cx).selected_value().copied().unwrap_or(0);
            let keep = if keep <= self.consoles.len() { keep } else { 0 };
            let items = items.clone();
            pick.update(cx, |s, cx| {
                s.set_items(items, window, cx);
                s.set_selected_index(Some(IndexPath::new(keep)), window, cx);
            });
        }
        cx.notify();
    }

    fn select(&mut self, is_left: bool, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let pick = if is_left {
            &self.left_pick
        } else {
            &self.right_pick
        };
        pick.update(cx, |s, cx| {
            s.set_selected_index(Some(IndexPath::new(ix)), window, cx)
        });
        self.load(is_left, ix, window, cx);
    }

    /// Put console `ix - 1`'s text in a side's editor (`0`: keep the text).
    fn load(&mut self, is_left: bool, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some((_, text)) = ix.checked_sub(1).and_then(|i| self.consoles.get(i)) else {
            return;
        };
        let text = text.clone();
        let editor = if is_left { &self.left } else { &self.right };
        editor.update(cx, |e, cx| e.set_value(text, window, cx));
        self.compare(cx);
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        let left = self.left.read(cx).value().to_string();
        let right = self.right.read(cx).value().to_string();
        let l: Vec<&str> = left.lines().collect();
        let r: Vec<&str> = right.lines().collect();
        let rows = diff_lines(&l, &r, self.ignore_whitespace);
        self.shown = Some((
            l.into_iter().map(str::to_owned).collect(),
            r.into_iter().map(str::to_owned).collect(),
            rows,
        ));
        cx.notify();
    }

    fn swap(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let left = self.left.read(cx).value().to_string();
        let right = self.right.read(cx).value().to_string();
        self.left.update(cx, |e, cx| e.set_value(right, window, cx));
        self.right.update(cx, |e, cx| e.set_value(left, window, cx));
        let (l, r) = (
            self.left_pick
                .read(cx)
                .selected_value()
                .copied()
                .unwrap_or(0),
            self.right_pick
                .read(cx)
                .selected_value()
                .copied()
                .unwrap_or(0),
        );
        self.left_pick.update(cx, |s, cx| {
            s.set_selected_index(Some(IndexPath::new(r)), window, cx)
        });
        self.right_pick.update(cx, |s, cx| {
            s.set_selected_index(Some(IndexPath::new(l)), window, cx)
        });
        self.compare(cx);
    }

    fn render_diff(&self, cx: &App) -> AnyElement {
        let theme = cx.theme();
        let Some((left, right, rows)) = &self.shown else {
            return div()
                .p_2()
                .text_sm()
                .text_color(theme.muted_foreground)
                .child("Pick two consoles or paste SQL into both editors, then Compare.")
                .into_any_element();
        };
        let mono = theme.mono_font_family.clone();
        let num_w = px(40.);
        let side = |line: Option<usize>,
                    lines: &[String],
                    bg: Option<Hsla>,
                    segments: Option<Vec<(String, bool)>>,
                    mark: Hsla| {
            let text = line.and_then(|i| lines.get(i)).cloned().unwrap_or_default();
            let content: AnyElement = match segments {
                Some(segs) => h_flex()
                    .children(segs.into_iter().map(|(t, differs)| {
                        div()
                            .whitespace_nowrap()
                            .when(differs, |d| d.bg(mark.opacity(0.45)))
                            .child(t)
                    }))
                    .into_any_element(),
                None => div()
                    .whitespace_nowrap()
                    .child(if text.is_empty() {
                        " ".to_owned()
                    } else {
                        text
                    })
                    .into_any_element(),
            };
            h_flex()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .when_some(bg, |d, bg| d.bg(bg))
                .child(
                    div()
                        .w(num_w)
                        .flex_none()
                        .pr_1()
                        .text_color(theme.muted_foreground)
                        .text_right()
                        .child(line.map(|i| (i + 1).to_string()).unwrap_or_default()),
                )
                .child(div().pl_1().child(content))
        };
        let body = rows.iter().take(MAX_ROWS).map(|row| {
            let (lbg, rbg) = match row.tag {
                LineTag::Equal => (None, None),
                LineTag::Removed => (
                    Some(theme.danger.opacity(0.18)),
                    Some(theme.muted.opacity(0.5)),
                ),
                LineTag::Added => (
                    Some(theme.muted.opacity(0.5)),
                    Some(theme.success.opacity(0.18)),
                ),
                LineTag::Changed => (
                    Some(theme.warning.opacity(0.18)),
                    Some(theme.warning.opacity(0.18)),
                ),
            };
            let (lseg, rseg) = match (row.tag, row.left, row.right) {
                (LineTag::Changed, Some(l), Some(r)) => {
                    let (a, b) = inline_changes(&left[l], &right[r]);
                    (Some(a), Some(b))
                }
                _ => (None, None),
            };
            h_flex()
                .w_full()
                .child(side(row.left, left, lbg, lseg, theme.danger))
                .child(div().w(px(1.)).h_full().bg(theme.border))
                .child(side(row.right, right, rbg, rseg, theme.success))
        });
        let more = rows.len().saturating_sub(MAX_ROWS);
        div()
            .id("sqldiff-rows")
            .size_full()
            .overflow_y_scroll()
            .font_family(mono)
            .text_xs()
            .child(v_flex().children(body).when(more > 0, |d| {
                d.child(
                    div()
                        .p_1()
                        .text_color(theme.muted_foreground)
                        .child(format!("… {more} more row(s) not shown")),
                )
            }))
            .into_any_element()
    }
}

impl Render for SqlDiffPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let stats = self.shown.as_ref().map(|(_, _, rows)| {
            let (a, r, c) = diff_stats(rows);
            if a + r + c == 0 {
                "No differences.".to_string()
            } else {
                format!("{a} added · {r} removed · {c} changed line(s)")
            }
        });
        let ignore = self.ignore_whitespace;
        let editor_pane = |label: &'static str, pick: &Pick, editor: &Entity<EditorState>| {
            v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .gap_1()
                .child(
                    h_flex()
                        .gap_2()
                        .child(div().text_sm().font_semibold().child(label))
                        .child(div().w(px(260.)).child(Select::new(pick).small())),
                )
                .child(div().flex_1().min_h_0().child(Editor::new(editor).h_full()))
        };
        v_flex()
            .size_full()
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("sqldiff-compare")
                            .small()
                            .primary()
                            .label("Compare")
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                    )
                    .child(
                        Button::new("sqldiff-swap")
                            .small()
                            .label("Swap")
                            .on_click(cx.listener(|this, _, window, cx| this.swap(window, cx))),
                    )
                    .child(
                        Button::new("sqldiff-reload")
                            .small()
                            .ghost()
                            .label("Reload consoles")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.reload_consoles(window, cx)),
                            ),
                    )
                    .child(
                        Checkbox::new("sqldiff-ws")
                            .small()
                            .label("Ignore whitespace")
                            .checked(ignore)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.ignore_whitespace = *checked;
                                this.compare(cx);
                            })),
                    )
                    .child(div().flex_1())
                    .when_some(stats, |d, s| {
                        d.child(div().text_sm().text_color(theme.muted_foreground).child(s))
                    }),
            )
            .child(
                h_flex()
                    .h(px(230.))
                    .flex_none()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(editor_pane("Left", &self.left_pick, &self.left))
                    .child(editor_pane("Right", &self.right_pick, &self.right)),
            )
            .child(div().flex_1().min_h_0().child(self.render_diff(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::{LineTag, diff_lines, diff_stats, inline_changes};

    #[test]
    fn pairs_replacements_as_changed() {
        let left = ["SELECT a", "FROM t", "WHERE x = 1", "ORDER BY a"];
        let right = ["SELECT a, b", "FROM t", "ORDER BY a", "LIMIT 10"];
        let rows = diff_lines(&left, &right, false);
        let tags: Vec<LineTag> = rows.iter().map(|r| r.tag).collect();
        assert_eq!(
            tags,
            [
                LineTag::Changed,
                LineTag::Equal,
                LineTag::Removed,
                LineTag::Equal,
                LineTag::Added
            ]
        );
        assert_eq!(rows[0].left, Some(0));
        assert_eq!(rows[0].right, Some(0));
        assert_eq!(rows[4].right, Some(3));
        assert_eq!(diff_stats(&rows), (1, 1, 1));
    }

    #[test]
    fn ignores_whitespace_on_request() {
        let left = ["select  a", "  from t"];
        let right = ["select a", "from t "];
        assert_eq!(diff_stats(&diff_lines(&left, &right, false)), (0, 0, 2));
        assert_eq!(diff_stats(&diff_lines(&left, &right, true)), (0, 0, 0));
    }

    #[test]
    fn marks_changed_words() {
        let (l, r) = inline_changes("SELECT a FROM t", "SELECT b FROM t");
        assert!(l.iter().any(|(t, d)| *d && t.contains('a')));
        assert!(r.iter().any(|(t, d)| *d && t.contains('b')));
        assert!(l.iter().any(|(t, d)| !*d && t.contains("FROM t")));
    }
}
