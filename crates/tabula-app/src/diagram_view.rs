//! ER Diagram tool tab: reads a schema with `tabula-introspect`, lays it out
//! with `tabula-diagram` and draws it on a custom canvas.
//!
//! Interaction: drag a table to move it, drag the background to pan, the
//! wheel pans (Shift: horizontally), Ctrl+wheel zooms around the pointer.
//! The toolbar zooms, fits, re-runs the automatic layout, toggles column
//! types, exports SVG and saves / opens `.tabula-diagram` layouts.

use std::cell::Cell;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, WindowExt as _,
    h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_core::DriverKind;
use tabula_diagram::persist::{self, SavedLayout, ViewSettings};
use tabula_diagram::render::{self as geo, Mark, Pt};
use tabula_diagram::{Diagram, auto_layout, filter_tables, from_schema};
use tabula_meta::SchemaObjects;

use crate::connection_manager::Choice;
use crate::tools::{ToolContext, ToolEvent};

const MIN_ZOOM: f32 = 0.08;
const MAX_ZOOM: f32 = 3.0;
/// Below this zoom, column rows are drawn as bars instead of text.
const DETAIL_ZOOM: f32 = 0.4;

enum Drag {
    /// Moving table `index`; `grab` is the pointer offset inside the box.
    Node { index: usize, grab: Pt },
    /// Panning: pointer and pan at the start.
    Pan {
        start: Point<Pixels>,
        pan: (f32, f32),
    },
}

pub struct DiagramPanel {
    ctx: ToolContext,
    /// Database drawn (PostgreSQL; `None` is the connection's default).
    database: Option<String>,
    db_select: Entity<SelectState<Vec<Choice<Option<String>>>>>,
    schema_select: Entity<SelectState<Vec<Choice<String>>>>,
    schemas: Vec<String>,
    filter: Entity<InputState>,
    diagram: Rc<Diagram>,
    /// Filter the shown diagram was built with.
    built_filter: String,
    zoom: f32,
    /// Screen offset (px) of the diagram origin inside the canvas.
    pan: (f32, f32),
    show_types: bool,
    /// The user moved tables since the last automatic layout.
    moved: bool,
    selected: Option<String>,
    drag: Option<Drag>,
    /// Canvas bounds of the last frame (for fit and zoom buttons).
    canvas_bounds: Rc<Cell<Bounds<Pixels>>>,
    fit_pending: bool,
    loading: bool,
    status: String,
    error: Option<String>,
    _task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ToolEvent> for DiagramPanel {}

impl DiagramPanel {
    pub fn new(
        ctx: ToolContext,
        database: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let schema_select = cx.new(|cx| SelectState::new(Vec::new(), None, window, cx));
        // PostgreSQL databases are separate catalogs: pick which one to draw.
        // (MySQL databases are the schemas listed by the schema picker.)
        let (names, default) = {
            let d = ctx.databases.read(cx);
            (d.names().to_vec(), d.default_name().map(str::to_owned))
        };
        let shown = database.clone().or(default.clone());
        let db_items: Vec<Choice<Option<String>>> = names
            .iter()
            .map(|n| {
                let value = (Some(n) != default.as_ref()).then(|| n.clone());
                Choice::new(value, n.clone())
            })
            .collect();
        let db_ix = names.iter().position(|n| Some(n) == shown.as_ref());
        let db_select =
            cx.new(|cx| SelectState::new(db_items, db_ix.map(IndexPath::new), window, cx));
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("tables: all, or e.g. orders, s11_*")
        });
        let subscriptions = vec![
            cx.subscribe_in(
                &db_select,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<Option<String>>>>, window, cx| {
                    if let SelectEvent::Confirm(Some(db)) = event {
                        this.database = db.clone();
                        this.load_schemas(window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &schema_select,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<String>>>, window, cx| {
                    if let SelectEvent::Confirm(Some(_)) = event {
                        this.load(None, window, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &filter,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.load(None, window, cx);
                    }
                },
            ),
        ];
        let mut this = Self {
            ctx,
            database,
            db_select,
            schema_select,
            schemas: Vec::new(),
            filter,
            diagram: Rc::new(Diagram::default()),
            built_filter: String::new(),
            zoom: 1.0,
            pan: (0.0, 0.0),
            show_types: true,
            moved: false,
            selected: None,
            drag: None,
            canvas_bounds: Rc::new(Cell::new(Bounds::default())),
            fit_pending: false,
            loading: false,
            status: String::new(),
            error: None,
            _task: None,
            _subscriptions: subscriptions,
        };
        this.load_schemas(window, cx);
        this
    }

    /// PostgreSQL with several databases: the toolbar picks one.
    fn picks_database(&self, cx: &App) -> bool {
        self.ctx.kind() == DriverKind::Postgres && self.ctx.databases.read(cx).names().len() > 1
    }

    fn schema(&self, cx: &App) -> Option<String> {
        self.schema_select.read(cx).selected_value().cloned()
    }

    /// List the schemas (MySQL: databases), select the current one and load it.
    fn load_schemas(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let meta = self.ctx.databases.read(cx).default_metadata();
        // The cached current schema belongs to the default database.
        let preferred = match self.database {
            None => meta.read(cx).catalog().default_schema.clone(),
            Some(_) => None,
        };
        let ctx = self.ctx.clone();
        let database = self.database.clone();
        self.loading = true;
        self.status = "Reading schemas…".into();
        let task = crate::runtime::run(async move {
            let conn = ctx.open(database).await?;
            let schemas = conn.list_schemas().await?;
            let current = match conn.kind() {
                DriverKind::Postgres => current_value(&*conn, "SELECT current_schema()").await,
                DriverKind::MySql => current_value(&*conn, "SELECT DATABASE()").await,
                DriverKind::Sqlite => Some("main".to_string()),
            };
            Ok((schemas, current))
        });
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok((schemas, current)) => {
                        let ix = preferred
                            .or(current)
                            .and_then(|p| schemas.iter().position(|s| *s == p))
                            .or_else(|| schemas.iter().position(|s| s == "public"))
                            .or((!schemas.is_empty()).then_some(0));
                        this.schemas = schemas.clone();
                        let items: Vec<Choice<String>> = schemas
                            .into_iter()
                            .map(|s| Choice::new(s.clone(), s))
                            .collect();
                        this.schema_select.update(cx, |s, cx| {
                            s.set_items(items, window, cx);
                            s.set_selected_index(ix.map(IndexPath::new), window, cx);
                        });
                        this.status.clear();
                        this.load(None, window, cx);
                    }
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Introspect the selected schema and rebuild the diagram (then put the
    /// boxes where `layout` says, when given).
    fn load(&mut self, layout: Option<SavedLayout>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(schema) = self.schema(cx) else {
            return;
        };
        let filter = self.filter.read(cx).value().trim().to_string();
        let ctx = self.ctx.clone();
        let database = self.database.clone();
        self.loading = true;
        self.error = None;
        self.status = format!("Reading {schema}…");
        cx.notify();
        let started = Instant::now();
        let task = crate::runtime::run(async move {
            let conn = ctx.open(database).await?;
            tabula_introspect::introspect_schema(&*conn, &schema).await
        });
        self._task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            this.update_in(cx, |this, _, cx| {
                this.loading = false;
                match result {
                    Ok(objects) => this.build(&objects, &filter, layout, started),
                    Err(e) => {
                        this.status.clear();
                        this.error = Some(e.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    fn build(
        &mut self,
        objects: &SchemaObjects,
        filter: &str,
        layout: Option<SavedLayout>,
        started: Instant,
    ) {
        let mut diagram = from_schema(&filter_tables(objects, filter));
        geo::fit_node_widths(&mut diagram, self.show_types);
        auto_layout(&mut diagram.nodes, &diagram.edges);
        let mut note = String::new();
        match &layout {
            Some(l) => {
                let report = l.apply(&mut diagram);
                self.zoom = l.view.zoom.clamp(MIN_ZOOM, MAX_ZOOM);
                self.pan = (l.view.pan_x, l.view.pan_y);
                self.moved = true;
                if !report.missing.is_empty() {
                    note = format!(" · {} saved tables no longer exist", report.missing.len());
                }
                if !report.added.is_empty() {
                    note.push_str(&format!(
                        " · {} new tables placed below",
                        report.added.len()
                    ));
                }
            }
            None => {
                self.moved = false;
                self.fit_pending = true;
            }
        }
        self.status = format!(
            "{} tables · {} relationships · {} ms{note}",
            diagram.nodes.len(),
            diagram.edges.len(),
            started.elapsed().as_millis()
        );
        if objects.tables.is_empty() {
            self.status = format!("{} has no tables", objects.schema);
        } else if diagram.nodes.is_empty() {
            self.status = format!("No table of {} matches the filter", objects.schema);
        }
        self.selected = None;
        self.drag = None;
        self.built_filter = filter.to_string();
        self.diagram = Rc::new(diagram);
    }

    // ----- view ----------------------------------------------------------

    fn fit(&mut self) {
        let b = self.canvas_bounds.get();
        let (w, h) = (f32::from(b.size.width), f32::from(b.size.height));
        let Some((x0, y0, x1, y1)) = geo::bounds(&self.diagram) else {
            self.zoom = 1.0;
            self.pan = (0.0, 0.0);
            return;
        };
        if w < 10.0 || h < 10.0 {
            return;
        }
        let margin = 24.0;
        let zoom = ((w - 2.0 * margin) / (x1 - x0))
            .min((h - 2.0 * margin) / (y1 - y0))
            .clamp(MIN_ZOOM, 1.25);
        self.zoom = zoom;
        self.pan = (
            (w - (x1 - x0) * zoom) / 2.0 - x0 * zoom,
            (h - (y1 - y0) * zoom) / 2.0 - y0 * zoom,
        );
        self.fit_pending = false;
    }

    /// Zoom by `factor` keeping the canvas point `anchor` (px, canvas-relative) fixed.
    fn zoom_at(&mut self, factor: f32, anchor: (f32, f32)) {
        let new = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let dx = (anchor.0 - self.pan.0) / self.zoom;
        let dy = (anchor.1 - self.pan.1) / self.zoom;
        self.zoom = new;
        self.pan = (anchor.0 - dx * new, anchor.1 - dy * new);
    }

    fn zoom_center(&mut self, factor: f32, cx: &mut Context<Self>) {
        let b = self.canvas_bounds.get();
        let c = (
            f32::from(b.size.width) / 2.0,
            f32::from(b.size.height) / 2.0,
        );
        self.zoom_at(factor, c);
        cx.notify();
    }

    fn relayout(&mut self, cx: &mut Context<Self>) {
        let d = Rc::make_mut(&mut self.diagram);
        auto_layout(&mut d.nodes, &d.edges);
        self.moved = false;
        self.fit();
        cx.notify();
    }

    fn set_show_types(&mut self, show: bool, cx: &mut Context<Self>) {
        self.show_types = show;
        let d = Rc::make_mut(&mut self.diagram);
        geo::fit_node_widths(d, show);
        if !self.moved {
            auto_layout(&mut d.nodes, &d.edges);
        }
        cx.notify();
    }

    /// Canvas-relative px → diagram units.
    fn to_diagram(&self, p: Point<Pixels>) -> Pt {
        let o = self.canvas_bounds.get().origin;
        Pt::new(
            (f32::from(p.x - o.x) - self.pan.0) / self.zoom,
            (f32::from(p.y - o.y) - self.pan.1) / self.zoom,
        )
    }

    fn mouse_down(&mut self, ev: &MouseDownEvent, cx: &mut Context<Self>) {
        let p = self.to_diagram(ev.position);
        match geo::hit_test(&self.diagram, p) {
            Some(i) => {
                let d = Rc::make_mut(&mut self.diagram);
                // Bring to front.
                let node = d.nodes.remove(i);
                let grab = Pt::new(p.x - node.x, p.y - node.y);
                self.selected = Some(node.table.clone());
                d.nodes.push(node);
                self.drag = Some(Drag::Node {
                    index: d.nodes.len() - 1,
                    grab,
                });
            }
            None => {
                self.selected = None;
                self.drag = Some(Drag::Pan {
                    start: ev.position,
                    pan: self.pan,
                });
            }
        }
        cx.notify();
    }

    fn mouse_move(&mut self, ev: &MouseMoveEvent, cx: &mut Context<Self>) {
        if ev.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        match self.drag {
            Some(Drag::Node { index, grab }) => {
                let p = self.to_diagram(ev.position);
                let d = Rc::make_mut(&mut self.diagram);
                if let Some(n) = d.nodes.get_mut(index) {
                    n.x = (p.x - grab.x).round();
                    n.y = (p.y - grab.y).round();
                    self.moved = true;
                }
            }
            Some(Drag::Pan { start, pan }) => {
                self.pan = (
                    pan.0 + f32::from(ev.position.x - start.x),
                    pan.1 + f32::from(ev.position.y - start.y),
                );
            }
            None => return,
        }
        cx.notify();
    }

    fn scroll(&mut self, ev: &ScrollEvent, cx: &mut Context<Self>) {
        let delta = ev.delta.pixel_delta(px(20.));
        let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
        if ev.modifiers.control || ev.modifiers.platform {
            let o = self.canvas_bounds.get().origin;
            let anchor = (
                f32::from(ev.position.x - o.x),
                f32::from(ev.position.y - o.y),
            );
            let factor = (1.0 + dy * 0.004).clamp(0.5, 2.0);
            self.zoom_at(factor, anchor);
        } else if ev.modifiers.shift && dx == 0.0 {
            self.pan.0 += dy;
        } else {
            self.pan.0 += dx;
            self.pan.1 += dy;
        }
        cx.notify();
    }

    // ----- files ---------------------------------------------------------

    fn export_svg(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diagram.nodes.is_empty() {
            return;
        }
        let svg = geo::to_svg(&self.diagram, self.show_types);
        save_text_file(format!("{}.svg", self.diagram.schema), svg, window, cx);
    }

    fn save_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diagram.nodes.is_empty() {
            return;
        }
        let layout = SavedLayout::capture(
            &self.diagram,
            &self.built_filter,
            ViewSettings {
                zoom: self.zoom,
                pan_x: self.pan.0,
                pan_y: self.pan.1,
                show_types: self.show_types,
            },
        );
        save_text_file(
            format!("{}.{}", self.diagram.schema, persist::EXTENSION),
            layout.to_json(),
            window,
            cx,
        );
    }

    fn open_layout(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        open_text_file(
            format!("diagram.{}", persist::EXTENSION),
            move |text, window, cx| {
                let layout = match SavedLayout::from_json(&text) {
                    Ok(l) => l,
                    Err(e) => {
                        window.push_notification(Notification::error(e), cx);
                        return;
                    }
                };
                this.update(cx, |this, cx| this.apply_layout_file(layout, window, cx))
                    .ok();
            },
            window,
            cx,
        );
    }

    fn apply_layout_file(
        &mut self,
        layout: SavedLayout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ix = self.schemas.iter().position(|s| *s == layout.schema);
        if let Some(ix) = ix {
            self.schema_select.update(cx, |s, cx| {
                s.set_selected_index(Some(IndexPath::new(ix)), window, cx)
            });
        } else {
            window.push_notification(
                Notification::error(format!(
                    "Schema `{}` of the layout is not on this server.",
                    layout.schema
                )),
                cx,
            );
            return;
        }
        let filter = layout.filter.clone();
        self.filter
            .update(cx, |i, cx| i.set_value(filter, window, cx));
        self.show_types = layout.view.show_types;
        self.load(Some(layout), window, cx);
    }
}

/// First column of the first row of `sql`, as text.
pub(crate) async fn current_value(conn: &dyn tabula_core::Connection, sql: &str) -> Option<String> {
    use futures::StreamExt as _;
    let mut stream = conn.execute(sql, 1).await.ok()?;
    while let Some(ev) = stream.next().await {
        if let Ok(tabula_core::QueryEvent::Rows(rows)) = ev
            && let Some(v) = rows.first().and_then(|r| r.first())
            && !v.is_null()
        {
            return Some(v.display().into_owned());
        }
    }
    None
}

fn default_dir() -> PathBuf {
    dirs::document_dir()
        .or_else(dirs::home_dir)
        .unwrap_or_else(|| PathBuf::from("."))
}

fn write_file(path: PathBuf, contents: String, window: &mut Window, cx: &mut App) {
    let note = match std::fs::write(&path, contents) {
        Ok(()) => Notification::success(format!("Saved {}", path.display())),
        Err(e) => Notification::error(format!("Cannot write {}: {e}", path.display())),
    };
    window.push_notification(note, cx);
}

/// Ask where to save `contents` (the platform dialog, or a path field when it
/// cannot be shown) and write it there.
pub(crate) fn save_text_file(
    suggested: String,
    contents: String,
    window: &mut Window,
    cx: &mut App,
) {
    let dir = default_dir();
    let picked = cx.prompt_for_new_path(&dir, Some(&suggested));
    window
        .spawn(cx, async move |cx| {
            let fallback = match picked.await {
                Ok(Ok(Some(path))) => {
                    cx.update(|window, cx| write_file(path, contents, window, cx))
                        .ok();
                    return;
                }
                Ok(Ok(None)) => return,
                Ok(Err(_)) | Err(_) => dir.join(&suggested),
            };
            cx.update(|window, cx| {
                path_dialog(
                    "Save as",
                    fallback,
                    move |path, window, cx| write_file(path, contents.clone(), window, cx),
                    window,
                    cx,
                )
            })
            .ok();
        })
        .detach();
}

/// Ask for a file to open (the platform dialog, or a path field) and pass
/// its text to `on_text`.
pub(crate) fn open_text_file(
    suggested: String,
    on_text: impl Fn(String, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let dir = default_dir();
    let picked = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: false,
        prompt: None,
    });
    let read = move |path: PathBuf, window: &mut Window, cx: &mut App| match std::fs::read_to_string(
        &path,
    ) {
        Ok(text) => on_text(text, window, cx),
        Err(e) => window.push_notification(
            Notification::error(format!("Cannot read {}: {e}", path.display())),
            cx,
        ),
    };
    window
        .spawn(cx, async move |cx| match picked.await {
            Ok(Ok(Some(paths))) => {
                if let Some(path) = paths.into_iter().next() {
                    cx.update(|window, cx| read(path, window, cx)).ok();
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(_)) | Err(_) => {
                cx.update(|window, cx| path_dialog("Open", dir.join(&suggested), read, window, cx))
                    .ok();
            }
        })
        .detach();
}

/// A dialog with a path field, for when the platform file dialog is unavailable.
fn path_dialog(
    title: &'static str,
    initial: PathBuf,
    on_ok: impl Fn(PathBuf, &mut Window, &mut App) + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    let input =
        cx.new(|cx| InputState::new(window, cx).default_value(initial.display().to_string()));
    let on_ok = Rc::new(on_ok);
    let field = input.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let (field, on_ok) = (field.clone(), on_ok.clone());
        dialog
            .title(title)
            .w(px(560.))
            .child(
                v_flex()
                    .gap_2()
                    .child(div().text_xs().child("File path"))
                    .child(Input::new(&field).small()),
            )
            .footer(
                h_flex().w_full().justify_end().child(
                    Button::new("path-ok")
                        .small()
                        .primary()
                        .label(title)
                        .on_click(move |_, window, cx| {
                            let path = field.read(cx).value().trim().to_string();
                            if path.is_empty() {
                                return;
                            }
                            window.close_dialog(cx);
                            on_ok(expand_home(&path), window, cx);
                        }),
                ),
            )
    });
    window.defer(cx, move |window, cx| {
        input.update(cx, |i, cx| i.focus(window, cx))
    });
}

fn expand_home(path: &str) -> PathBuf {
    match path.strip_prefix("~/") {
        Some(rest) => dirs::home_dir().map_or_else(|| PathBuf::from(path), |h| h.join(rest)),
        None => PathBuf::from(path),
    }
}

// ----- painting ----------------------------------------------------------

#[derive(Clone, Copy)]
struct Colors {
    background: Hsla,
    box_bg: Hsla,
    header: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    line: Hsla,
    accent: Hsla,
    pk: Hsla,
}

/// Everything the canvas paints, captured at render time.
struct Scene {
    diagram: Rc<Diagram>,
    zoom: f32,
    pan: (f32, f32),
    show_types: bool,
    selected: Option<String>,
    colors: Colors,
}

fn paint_scene(scene: &Scene, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    let Scene {
        diagram,
        zoom,
        pan,
        show_types,
        selected,
        colors: c,
    } = scene;
    let (z, pan) = (*zoom, *pan);
    let ox = f32::from(bounds.origin.x) + pan.0;
    let oy = f32::from(bounds.origin.y) + pan.1;
    let sp = |p: Pt| point(px(ox + p.x * z), px(oy + p.y * z));
    let visible = |x: f32, y: f32, w: f32, h: f32| {
        let (sx, sy) = (ox + x * z, oy + y * z);
        sx + w * z >= f32::from(bounds.origin.x)
            && sy + h * z >= f32::from(bounds.origin.y)
            && sx <= f32::from(bounds.origin.x + bounds.size.width)
            && sy <= f32::from(bounds.origin.y + bounds.size.height)
    };

    window.paint_quad(fill(bounds, c.background));
    let index = geo::node_index(diagram);

    // Relationship lines under the boxes; drawn again faintly over them
    // afterwards, so a line passing behind a table is not mistaken for one
    // ending at it.
    let stroke = (1.2 * z).clamp(0.6, 2.0);
    let line_path = |g: &geo::EdgeGeometry, width: f32| {
        let mut path = PathBuilder::stroke(px(width));
        path.move_to(sp(g.start));
        path.line_to(sp(g.a));
        path.cubic_bezier_to(sp(g.b), sp(g.c1), sp(g.c2));
        path.line_to(sp(g.end));
        path.build().ok()
    };
    let mut overlay = Vec::new();
    for e in &diagram.edges {
        let (Some(&f), Some(&t)) = (
            index.get(e.from_table.as_str()),
            index.get(e.to_table.as_str()),
        ) else {
            continue;
        };
        let (from, to) = (&diagram.nodes[f], &diagram.nodes[t]);
        let g = geo::route(from, to, e);
        let (lx0, lx1) = (
            g.c1.x.min(g.c2.x).min(g.start.x).min(g.end.x),
            g.c1.x.max(g.c2.x).max(g.start.x).max(g.end.x),
        );
        let (ly0, ly1) = (g.start.y.min(g.end.y), g.start.y.max(g.end.y));
        if !visible(lx0, ly0, lx1 - lx0 + 1.0, ly1 - ly0 + 1.0) {
            continue;
        }
        let hot = selected
            .as_deref()
            .is_some_and(|s| s == e.from_table || s == e.to_table);
        let color = if hot { c.accent } else { c.line };
        let width = if hot { stroke * 1.8 } else { stroke };
        if let Some(p) = line_path(&g, width) {
            window.paint_path(p, color);
        }
        overlay.push((g.clone(), color, width));
        if z < 0.2 {
            continue;
        }
        for m in &g.marks {
            match *m {
                Mark::Line(a, b) => {
                    let mut path = PathBuilder::stroke(px(width));
                    path.move_to(sp(a));
                    path.line_to(sp(b));
                    if let Ok(p) = path.build() {
                        window.paint_path(p, color);
                    }
                }
                Mark::Circle(center, r) => {
                    let r = r * z;
                    let cp = sp(center);
                    window.paint_quad(quad(
                        Bounds::new(
                            point(cp.x - px(r), cp.y - px(r)),
                            size(px(2.0 * r), px(2.0 * r)),
                        ),
                        px(r),
                        c.box_bg,
                        px(width),
                        color,
                        BorderStyle::Solid,
                    ));
                }
            }
        }
    }

    // Table boxes.
    let font = window.text_style().font();
    let bold = Font {
        weight: FontWeight::BOLD,
        ..font.clone()
    };
    let semibold = Font {
        weight: FontWeight::SEMIBOLD,
        ..font.clone()
    };
    let text = |s: &str, f: &Font, size_px: f32, color: Hsla, window: &mut Window| {
        let s: SharedString = s.to_string().into();
        let run = TextRun {
            len: s.len(),
            font: f.clone(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        window
            .text_system()
            .shape_line(s, px(size_px), &[run], None)
    };
    let detail = z >= DETAIL_ZOOM;
    for n in &diagram.nodes {
        if !visible(n.x, n.y, n.width, n.height) {
            continue;
        }
        let hot = selected.as_deref() == Some(n.table.as_str());
        let rect = Bounds::new(
            sp(Pt::new(n.x, n.y)),
            size(px(n.width * z), px(n.height * z)),
        );
        let radius = px((4.0 * z).min(4.0));
        window.paint_quad(quad(
            rect,
            radius,
            c.box_bg,
            px(if hot { 2.0 } else { 1.0 }),
            if hot { c.accent } else { c.border },
            BorderStyle::Solid,
        ));
        let header = Bounds::new(
            rect.origin,
            size(rect.size.width, px(geo::HEADER_HEIGHT * z)),
        );
        window.paint_quad(quad(
            header,
            Corners {
                top_left: radius,
                top_right: radius,
                bottom_left: px(0.),
                bottom_right: px(0.),
            },
            n.group_color
                .as_deref()
                .and_then(|h| Rgba::try_from(h).ok())
                .map(Hsla::from)
                .unwrap_or(c.header),
            px(0.),
            c.border,
            BorderStyle::Solid,
        ));
        let title_size = (geo::FONT_SIZE + 1.0) * z;
        if title_size < 3.0 {
            continue;
        }
        window.with_content_mask(Some(ContentMask { bounds: rect }), |window| {
            let pad = geo::PAD_X * z;
            let line = text(&n.table, &bold, title_size, c.text, window);
            line.paint(
                point(rect.origin.x + px(pad), rect.origin.y),
                px(geo::HEADER_HEIGHT * z),
                TextAlign::Left,
                None,
                window,
                cx,
            )
            .ok();
            let row_h = geo::ROW_HEIGHT * z;
            for (i, col) in n.columns.iter().enumerate() {
                let top = rect.origin.y + px((geo::HEADER_HEIGHT + i as f32 * geo::ROW_HEIGHT) * z);
                if !detail {
                    let w = (col.name.len() as f32 * 6.0)
                        .min(n.width - 2.0 * geo::PAD_X - geo::MARKER_WIDTH);
                    window.paint_quad(fill(
                        Bounds::new(
                            point(
                                rect.origin.x + px((geo::PAD_X + geo::MARKER_WIDTH) * z),
                                top + px(row_h * 0.35),
                            ),
                            size(px(w * z), px((row_h * 0.3).max(1.0))),
                        ),
                        if col.primary_key {
                            c.pk
                        } else {
                            c.muted.opacity(0.5)
                        },
                    ));
                    continue;
                }
                let fs = geo::FONT_SIZE * z;
                let marker = geo::column_marker(col);
                if !marker.is_empty() {
                    let color = if col.primary_key { c.pk } else { c.accent };
                    text(marker, &bold, fs * 0.75, color, window)
                        .paint(
                            point(rect.origin.x + px(pad), top),
                            px(row_h),
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        )
                        .ok();
                }
                let f = if col.primary_key { &semibold } else { &font };
                text(&col.name, f, fs, c.text, window)
                    .paint(
                        point(rect.origin.x + px(pad + geo::MARKER_WIDTH * z), top),
                        px(row_h),
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .ok();
                if *show_types {
                    let line = text(&geo::type_label(col), &font, fs, c.muted, window);
                    let x = rect.origin.x + rect.size.width - px(pad) - line.width;
                    line.paint(point(x, top), px(row_h), TextAlign::Left, None, window, cx)
                        .ok();
                }
            }
        });
    }
    for (g, color, width) in &overlay {
        if let Some(p) = line_path(g, *width) {
            window.paint_path(p, color.opacity(0.3));
        }
    }
}

impl Render for DiagramPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.fit_pending && f32::from(self.canvas_bounds.get().size.width) > 10.0 {
            self.fit();
        }
        let theme = cx.theme().clone();
        let colors = Colors {
            background: theme.background,
            box_bg: theme.popover,
            header: theme.primary.opacity(0.16),
            border: theme.border,
            text: theme.foreground,
            muted: theme.muted_foreground,
            line: theme.muted_foreground.opacity(0.85),
            accent: theme.primary,
            pk: theme.warning,
        };
        let scene = Scene {
            diagram: self.diagram.clone(),
            zoom: self.zoom,
            pan: self.pan,
            show_types: self.show_types,
            selected: self.selected.clone(),
            colors,
        };
        let entity = cx.entity();
        let bounds_cell = self.canvas_bounds.clone();
        let dragging = self.drag.is_some();
        let fit_pending = self.fit_pending;
        let empty = self.diagram.nodes.is_empty();
        let has = !empty && !self.loading;
        let _ = window;

        let canvas_el = canvas(
            move |bounds, window, _| {
                let previous = bounds_cell.replace(bounds);
                if fit_pending && previous.size != bounds.size {
                    window.refresh();
                }
                window.insert_hitbox(bounds, HitboxBehavior::Normal)
            },
            move |bounds, hitbox, window, cx| {
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    paint_scene(&scene, bounds, window, cx);
                });
                window.set_cursor_style(
                    if dragging {
                        CursorStyle::ClosedHand
                    } else {
                        CursorStyle::Arrow
                    },
                    &hitbox,
                );
                let (e1, e2, e3, e4) = (entity.clone(), entity.clone(), entity.clone(), entity);
                let h1 = hitbox.clone();
                window.on_mouse_event(move |ev: &MouseDownEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble
                        && ev.button == MouseButton::Left
                        && h1.is_hovered(window)
                    {
                        e1.update(cx, |this, cx| this.mouse_down(ev, cx));
                    }
                });
                if dragging {
                    window.on_mouse_event(move |ev: &MouseMoveEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            e2.update(cx, |this, cx| this.mouse_move(ev, cx));
                        }
                    });
                    window.on_mouse_event(move |_: &MouseUpEvent, phase, _, cx| {
                        if phase == DispatchPhase::Bubble {
                            e3.update(cx, |this, cx| {
                                this.drag = None;
                                cx.notify();
                            });
                        }
                    });
                }
                let h2 = hitbox;
                window.on_mouse_event(move |ev: &ScrollEvent, phase, window, cx| {
                    if phase == DispatchPhase::Bubble && h2.is_hovered(window) {
                        e4.update(cx, |this, cx| this.scroll(ev, cx));
                    }
                });
            },
        )
        .size_full();

        let zoom_label = format!("{:.0}%", self.zoom * 100.0);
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
                    .flex_wrap()
                    .child(div().text_sm().font_semibold().child("ER Diagram"))
                    .when(self.picks_database(cx), |this| {
                        this.child(
                            div()
                                .w(px(170.))
                                .child(Select::new(&self.db_select).small().placeholder("Database")),
                        )
                    })
                    .child(div().w(px(170.)).child(Select::new(&self.schema_select).small()))
                    .child(div().w(px(260.)).child(match self.schema(cx) {
                        // Tick tables to draw just those; patterns like s11_* still work.
                        Some(schema) => crate::pick::input_multi(
                            "er-tables-pick",
                            &self.filter,
                            "Pick the tables to draw",
                            crate::pick::tables_of(&self.ctx, self.database.clone(), schema),
                        ),
                        None => Input::new(&self.filter).small(),
                    }))
                    .child(
                        Button::new("er-load")
                            .small()
                            .icon(IconName::RefreshCw)
                            .label(if self.loading { "Loading…" } else { "Load" })
                            .disabled(self.loading)
                            .on_click(cx.listener(|this, _, window, cx| this.load(None, window, cx))),
                    )
                    .child(div().w(px(1.)).h(px(18.)).bg(theme.border))
                    .child(
                        Button::new("er-zoom-out")
                            .small()
                            .ghost()
                            .icon(IconName::Minus)
                            .tooltip("Zoom out (Ctrl+wheel)")
                            .on_click(cx.listener(|this, _, _, cx| this.zoom_center(1.0 / 1.25, cx))),
                    )
                    .child(
                        div()
                            .w(px(44.))
                            .text_xs()
                            .text_center()
                            .text_color(theme.muted_foreground)
                            .child(zoom_label),
                    )
                    .child(
                        Button::new("er-zoom-in")
                            .small()
                            .ghost()
                            .icon(IconName::Plus)
                            .tooltip("Zoom in (Ctrl+wheel)")
                            .on_click(cx.listener(|this, _, _, cx| this.zoom_center(1.25, cx))),
                    )
                    .child(
                        Button::new("er-fit")
                            .small()
                            .ghost()
                            .label("Fit")
                            .disabled(!has)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.fit();
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("er-auto-layout")
                            .small()
                            .ghost()
                            .label("Auto layout")
                            .disabled(!has)
                            .on_click(cx.listener(|this, _, _, cx| this.relayout(cx))),
                    )
                    .child(
                        Checkbox::new("er-types")
                            .small()
                            .label("Types")
                            .checked(self.show_types)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.set_show_types(*checked, cx)
                            })),
                    )
                    .child(div().flex_1())
                    .child({
                        // File actions share one menu, so the toolbar fits on one line.
                        let view = cx.entity().downgrade();
                        let loading = self.loading;
                        Button::new("er-file-menu")
                            .small()
                            .icon(IconName::Download)
                            .label("File")
                            .dropdown_menu(move |menu, _, _| {
                                let item = |label: &'static str,
                                            enabled: bool,
                                            run: fn(&mut DiagramPanel, &mut Window, &mut Context<DiagramPanel>)| {
                                    let view = view.clone();
                                    PopupMenuItem::new(label).disabled(!enabled).on_click(
                                        move |_, window, cx| {
                                            view.update(cx, |v, cx| run(v, window, cx)).ok();
                                        },
                                    )
                                };
                                menu.item(item("Export SVG…", has, DiagramPanel::export_svg))
                                    .item(item("Save layout…", has, DiagramPanel::save_layout))
                                    .item(item("Open layout…", !loading, DiagramPanel::open_layout))
                            })
                    }                    ),
            )
            .child(
                h_flex()
                    .px_3()
                    .py_1()
                    .gap_2()
                    .text_xs()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().text_color(theme.muted_foreground).child(self.status.clone()))
                    .when_some(self.error.clone(), |el, e| {
                        el.child(div().text_color(theme.danger).child(e))
                    })
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child("Drag tables · drag background to pan · Ctrl+wheel to zoom"),
                    ),
            )
            .child(
                div()
                    .id("er-canvas")
                    .flex_1()
                    .min_h(px(0.))
                    .relative()
                    .overflow_hidden()
                    .child(canvas_el)
                    .when(empty && !self.loading, |el| {
                        el.child(
                            div()
                                .absolute()
                                .top(px(16.))
                                .left(px(16.))
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child("No tables to show. Pick a schema (and optionally a table filter) and press Load."),
                        )
                    }),
            )
    }
}
