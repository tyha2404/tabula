//! The filter popup of a result column (the funnel in each header): a
//! condition (`contains`, `=`, `>`, `is NULL`…) or a checklist of the
//! column's distinct values with their counts.

use std::collections::BTreeSet;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::select::{Select, SelectState};
use gpui_kit::component::table::TableState;
use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::connection_manager::Choice;
use crate::grid::{ColumnFilter, FilterOp};
use crate::results::ResultDelegate;

/// Distinct values listed at most.
const MAX_VALUES: usize = 1000;

pub struct ColumnFilterEditor {
    table: Option<WeakEntity<TableState<ResultDelegate>>>,
    col: usize,
    col_name: SharedString,
    op: Entity<SelectState<Vec<Choice<FilterOp>>>>,
    value: Entity<InputState>,
    search: Entity<InputState>,
    values: Vec<(Option<String>, usize)>,
    truncated: bool,
    checked: BTreeSet<Option<String>>,
    _subscriptions: Vec<Subscription>,
}

impl ColumnFilterEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let op = cx.new(|cx| {
            let items = FilterOp::ALL
                .iter()
                .map(|op| Choice::new(*op, op.to_string()))
                .collect();
            SelectState::new(items, Some(IndexPath::new(0)), window, cx)
        });
        let value = cx.new(|cx| InputState::new(window, cx).placeholder("value"));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search values…"));
        let subscriptions = vec![
            cx.subscribe_in(&value, window, |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.apply_condition(window, cx);
                }
            }),
            cx.subscribe(&search, |_, _, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    cx.notify();
                }
            }),
        ];
        Self {
            table: None,
            col: 0,
            col_name: SharedString::default(),
            op,
            value,
            search,
            values: Vec::new(),
            truncated: false,
            checked: BTreeSet::new(),
            _subscriptions: subscriptions,
        }
    }

    pub fn set_table(&mut self, table: WeakEntity<TableState<ResultDelegate>>) {
        self.table = Some(table);
    }

    /// Prepare for column `col`: its current filter and distinct values.
    pub fn open(&mut self, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(table) = self.table.as_ref().and_then(|t| t.upgrade()) else {
            return;
        };
        let (name, current, (values, truncated)) = {
            let data = &table.read(cx).delegate().data;
            (
                data.columns[col].name.clone(),
                data.column_filter(col).cloned(),
                data.distinct_values(col, MAX_VALUES),
            )
        };
        self.col = col;
        self.col_name = name.into();
        self.truncated = truncated;
        self.checked = match &current {
            Some(ColumnFilter::Values(keep)) => keep.clone(),
            _ => values.iter().map(|(k, _)| k.clone()).collect(),
        };
        self.values = values;
        let (op, text) = match current {
            Some(ColumnFilter::Condition { op, value }) => (op, value),
            _ => (FilterOp::Contains, String::new()),
        };
        let ix = FilterOp::ALL
            .iter()
            .position(|o| *o == op)
            .map(IndexPath::new);
        self.op
            .update(cx, |s, cx| s.set_selected_index(ix, window, cx));
        self.value.update(cx, |i, cx| {
            i.set_value(text, window, cx);
            i.focus(window, cx);
        });
        self.search.update(cx, |i, cx| i.set_value("", window, cx));
        cx.notify();
    }

    fn set_filter(&mut self, filter: Option<ColumnFilter>, cx: &mut Context<Self>) {
        let col = self.col;
        if let Some(table) = self.table.as_ref().and_then(|t| t.upgrade()) {
            let (panel, set_ix) = table.update(cx, |t, cx| {
                let d = t.delegate_mut();
                d.data.set_column_filter(col, filter);
                d.filter_open = None;
                let target = (d.panel.clone(), d.set_ix);
                t.refresh(cx);
                cx.notify();
                target
            });
            // Server-side paging re-queries with the new filters.
            cx.defer(move |cx| {
                panel
                    .update(cx, |p, cx| p.grid_view_changed(set_ix, cx))
                    .ok();
            });
        }
    }

    fn apply_condition(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let op = self
            .op
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(FilterOp::Contains);
        let value = self.value.read(cx).value().to_string();
        let filter = (!op.takes_value() || !value.is_empty())
            .then_some(ColumnFilter::Condition { op, value });
        self.set_filter(filter, cx);
    }

    fn apply_values(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let everything =
            !self.truncated && self.values.iter().all(|(k, _)| self.checked.contains(k));
        let filter = (!everything).then(|| ColumnFilter::Values(self.checked.clone()));
        self.set_filter(filter, cx);
    }

    fn clear(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.set_filter(None, cx);
    }

    fn visible_values(&self, cx: &App) -> Vec<(Option<String>, usize)> {
        let search = self.search.read(cx).value().to_lowercase();
        self.values
            .iter()
            .filter(|(k, _)| {
                search.is_empty()
                    || k.as_deref()
                        .unwrap_or("null")
                        .to_lowercase()
                        .contains(&search)
            })
            .cloned()
            .collect()
    }

    fn check_visible(&mut self, checked: bool, cx: &mut Context<Self>) {
        for (k, _) in self.visible_values(cx) {
            if checked {
                self.checked.insert(k);
            } else {
                self.checked.remove(&k);
            }
        }
        cx.notify();
    }
}

impl Render for ColumnFilterEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let op = self.op.read(cx).selected_value().copied();
        let needs_value = op.is_none_or(|o| o.takes_value());
        let visible = self.visible_values(cx);
        let rows = visible.iter().enumerate().map(|(i, (key, count))| {
            let checked = self.checked.contains(key);
            let label = key.clone().unwrap_or_else(|| "NULL".into());
            let key = key.clone();
            h_flex()
                .id(("filter-value", i))
                .gap_2()
                .px_1()
                .py_0p5()
                .rounded_sm()
                .hover(|this| this.bg(theme.accent))
                .child(
                    Checkbox::new(("filter-check", i))
                        .small()
                        .checked(checked)
                        .on_click(cx.listener({
                            let key = key.clone();
                            move |this, checked: &bool, _, cx| {
                                if *checked {
                                    this.checked.insert(key.clone());
                                } else {
                                    this.checked.remove(&key);
                                }
                                cx.notify();
                            }
                        })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_sm()
                        .when(key.is_none(), |this| this.italic().text_color(muted))
                        .child(label),
                )
                .child(div().text_xs().text_color(muted).child(count.to_string()))
        });

        v_flex()
            .w(px(320.))
            .gap_2()
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if event.keystroke.key == "escape"
                    && let Some(table) = this.table.as_ref().and_then(|t| t.upgrade())
                {
                    table.update(cx, |t, cx| {
                        t.delegate_mut().filter_open = None;
                        cx.notify();
                    });
                }
            }))
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(muted)
                    .child(format!("FILTER {}", self.col_name.to_uppercase())),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(div().w(px(130.)).child(Select::new(&self.op).small()))
                    .when(needs_value, |this| {
                        this.child(div().flex_1().child(Input::new(&self.value).small()))
                    })
                    .child(
                        Button::new("apply-condition")
                            .small()
                            .primary()
                            .label("Apply")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.apply_condition(window, cx)),
                            ),
                    ),
            )
            .child(div().h_px().bg(theme.border))
            .child(Input::new(&self.search).small().cleanable(true))
            .child(
                h_flex()
                    .gap_2()
                    .text_xs()
                    .child(
                        div()
                            .id("check-all")
                            .cursor_pointer()
                            .text_color(theme.link)
                            .child("Select all")
                            .on_click(cx.listener(|this, _, _, cx| this.check_visible(true, cx))),
                    )
                    .child(
                        div()
                            .id("check-none")
                            .cursor_pointer()
                            .text_color(theme.link)
                            .child("None")
                            .on_click(cx.listener(|this, _, _, cx| this.check_visible(false, cx))),
                    )
                    .child(div().flex_1())
                    .child(div().text_color(muted).child(format!(
                        "{} value(s){}",
                        self.values.len(),
                        if self.truncated { ", first shown" } else { "" }
                    ))),
            )
            .child(
                v_flex()
                    .id("filter-values")
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .children(rows),
            )
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("clear-filter")
                            .small()
                            .ghost()
                            .label("Clear")
                            .on_click(cx.listener(|this, _, window, cx| this.clear(window, cx))),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("apply-values")
                            .small()
                            .primary()
                            .label("Apply selection")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.apply_values(window, cx)),
                            ),
                    ),
            )
    }
}
