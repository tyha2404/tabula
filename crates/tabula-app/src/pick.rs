//! Dropdowns, one look across the app:
//!
//! - choosing from a fixed list: gpui-kit `Select`;
//! - a text field with suggestions ([`input`], [`field`]): the chevron sits
//!   inside the box, so it looks like a `Select`, but anything can still be
//!   typed (a new table name, an unusual value);
//! - a button that picks a value ([`menu_button`]): outlined, with a caret;
//! - an action menu (Copy, Export, Tools): a ghost button with a caret.
//!
//! The suggestions (databases, schemas, tables, types, sizes) are built when
//! the menu opens, so they are current and can start loading what is missing.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::{IconName, Sizable as _};
use gpui_kit::*;

use crate::tools::ToolContext;

/// What a pick menu shows when it opens.
pub enum Options {
    /// Values to choose from, with the label shown for each.
    Ready(Vec<(String, String)>),
    /// Still loading (e.g. a schema's tables): open it again in a moment.
    Loading,
    /// Nothing to offer, and why (shown as a disabled line).
    Unavailable(String),
}

impl Options {
    /// Values shown as they are.
    pub fn plain<I, S>(values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::Ready(
            values
                .into_iter()
                .map(|v| {
                    let v = v.into();
                    (v.clone(), v)
                })
                .collect(),
        )
    }
}

/// Builds the options when the menu opens.
pub type Source = Rc<dyn Fn(&mut App) -> Options>;

/// How a picked value goes into the field.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// The value replaces the text.
    Replace,
    /// The text is a comma-separated list: the value is added, or removed
    /// when already there.
    Toggle,
}

/// Values of a comma-separated list, trimmed, empty ones dropped.
pub fn list_items(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .collect()
}

/// `text` with `value` added to its comma-separated list, or removed if it
/// is already there.
pub fn toggle_item(text: &str, value: &str) -> String {
    let mut items = list_items(text);
    match items.iter().position(|v| v == value) {
        Some(ix) => {
            items.remove(ix);
        }
        None => items.push(value.to_owned()),
    }
    items.join(", ")
}

fn chevron(
    id: impl Into<ElementId>,
    input: &Entity<InputState>,
    tooltip: &'static str,
    source: Source,
    mode: Mode,
) -> impl IntoElement {
    let input = input.clone();
    Button::new(id)
        .xsmall()
        .ghost()
        .icon(IconName::ChevronDown)
        .tooltip(tooltip)
        .dropdown_menu(move |mut menu, _, cx| {
            let current = input.read(cx).value().to_string();
            let chosen = list_items(&current);
            menu = menu.scrollable(true).max_h(px(320.));
            match source(cx) {
                Options::Ready(values) if values.is_empty() => {
                    menu.item(PopupMenuItem::new("Nothing to choose from").disabled(true))
                }
                Options::Ready(values) => {
                    for (value, label) in values {
                        let input = input.clone();
                        let checked = match mode {
                            Mode::Replace => value == current.trim(),
                            Mode::Toggle => chosen.contains(&value),
                        };
                        menu = menu.item(PopupMenuItem::new(label).checked(checked).on_click(
                            move |_, window, cx| {
                                input.update(cx, |i, cx| {
                                    let text = match mode {
                                        Mode::Replace => value.clone(),
                                        Mode::Toggle => toggle_item(&i.value(), &value),
                                    };
                                    i.set_value(text, window, cx);
                                    // set_value is silent; views that regenerate
                                    // on typing (SQL previews) must hear it too.
                                    cx.emit(InputEvent::Change);
                                });
                            },
                        ));
                    }
                    menu
                }
                Options::Loading => {
                    menu.item(PopupMenuItem::new("Loading… open again in a moment").disabled(true))
                }
                Options::Unavailable(why) => menu.item(PopupMenuItem::new(why).disabled(true)),
            }
        })
}

/// A text input with suggestions: the chevron is inside the box.
pub fn input(
    id: impl Into<ElementId>,
    state: &Entity<InputState>,
    tooltip: &'static str,
    source: Source,
) -> Input {
    Input::new(state)
        .small()
        .suffix(chevron(id, state, tooltip, source, Mode::Replace))
}

/// Like [`input`] for a comma-separated list: each pick adds or removes one
/// value (checked when already in the list).
pub fn input_multi(
    id: impl Into<ElementId>,
    state: &Entity<InputState>,
    tooltip: &'static str,
    source: Source,
) -> Input {
    Input::new(state)
        .small()
        .suffix(chevron(id, state, tooltip, source, Mode::Toggle))
}

/// [`input`] at a fixed width.
pub fn field(
    id: impl Into<ElementId>,
    state: &Entity<InputState>,
    width: f32,
    tooltip: &'static str,
    source: Source,
) -> Div {
    div().w(px(width)).child(input(id, state, tooltip, source))
}

/// A button that opens a menu of values (shows the current one): outlined,
/// with a caret, like a `Select`.
pub fn menu_button(id: impl Into<ElementId>, label: impl Into<SharedString>) -> Button {
    Button::new(id)
        .small()
        .outline()
        .label(label)
        .dropdown_caret(true)
}

/// Fixed choices, e.g. batch sizes.
pub fn fixed(values: &'static [&'static str]) -> Source {
    Rc::new(move |_| Options::plain(values.iter().copied()))
}

/// Fixed choices with labels: `(value, label)`.
pub fn labeled(values: &'static [(&'static str, &'static str)]) -> Source {
    Rc::new(move |_| {
        Options::Ready(
            values
                .iter()
                .map(|(v, l)| ((*v).to_owned(), (*l).to_owned()))
                .collect(),
        )
    })
}

/// Databases of the current connection.
pub fn databases(ctx: &ToolContext) -> Source {
    let databases = ctx.databases.clone();
    Rc::new(move |cx| {
        let names = databases.read(cx).names().to_vec();
        if names.is_empty() {
            Options::Unavailable("This connection lists no databases".into())
        } else {
            Options::plain(names)
        }
    })
}

/// Schemas of `database` (the input's current text; empty = default).
pub fn schemas(ctx: &ToolContext, database: Option<Entity<InputState>>) -> Source {
    let databases = ctx.databases.clone();
    Rc::new(move |cx| {
        let db = database
            .as_ref()
            .map(|d| d.read(cx).value().trim().to_owned())
            .filter(|d| !d.is_empty());
        let meta = databases.update(cx, |d, cx| d.metadata(db.as_deref(), cx));
        let catalog = meta.read(cx).catalog();
        if catalog.schemas.is_empty() {
            return Options::Loading;
        }
        // The user's schemas first, the system ones at the end.
        let mut names: Vec<String> = catalog.schemas.iter().map(|s| s.name.clone()).collect();
        names.sort_by_key(|n| is_system_schema(n));
        Options::plain(names)
    })
}

/// Tables (and views, marked) of `schema` in `database`, both read from
/// inputs; loads the schema on first open.
pub fn tables(
    ctx: &ToolContext,
    database: Option<Entity<InputState>>,
    schema: Entity<InputState>,
) -> Source {
    let databases = ctx.databases.clone();
    Rc::new(move |cx| {
        let db = database
            .as_ref()
            .map(|d| d.read(cx).value().trim().to_owned())
            .filter(|d| !d.is_empty());
        let schema = schema.read(cx).value().trim().to_owned();
        table_options(&databases, db, schema, cx)
    })
}

/// Tables of a known `schema` in `database` (`None` = the default one).
pub fn tables_of(ctx: &ToolContext, database: Option<String>, schema: String) -> Source {
    let databases = ctx.databases.clone();
    Rc::new(move |cx| table_options(&databases, database.clone(), schema.clone(), cx))
}

fn table_options(
    databases: &Entity<crate::databases::Databases>,
    db: Option<String>,
    schema: String,
    cx: &mut App,
) -> Options {
    let meta = databases.update(cx, |d, cx| d.metadata(db.as_deref(), cx));
    let catalog = meta.read(cx).catalog();
    let name = if schema.is_empty() {
        catalog.default_schema.clone().unwrap_or_default()
    } else {
        schema
    };
    if let Some(error) = meta.read(cx).error(&name) {
        tracing::info!("tables of {name}: {error}");
        return Options::Unavailable("Could not load this schema's tables".into());
    }
    match catalog.schema(&name).map(|s| s.tables.clone()) {
        Some(Some(tables)) => Options::Ready(
            tables
                .into_iter()
                .map(|t| {
                    let label = if t.view {
                        format!("{}  (view)", t.name)
                    } else {
                        t.name.clone()
                    };
                    (t.name, label)
                })
                .collect(),
        ),
        Some(None) => {
            meta.update(cx, |m, cx| m.ensure_schema(&name, cx));
            Options::Loading
        }
        None if catalog.schemas.is_empty() => Options::Loading,
        None => Options::Unavailable("Unknown schema: pick one first".into()),
    }
}

/// Columns of `table` (read from an input) in `schema` / `database`.
pub fn columns(
    ctx: &ToolContext,
    database: Option<Entity<InputState>>,
    schema: Entity<InputState>,
    table: Entity<InputState>,
) -> Source {
    let databases = ctx.databases.clone();
    Rc::new(move |cx| {
        let db = database
            .as_ref()
            .map(|d| d.read(cx).value().trim().to_owned())
            .filter(|d| !d.is_empty());
        let table_name = table.read(cx).value().trim().to_owned();
        if table_name.is_empty() {
            return Options::Unavailable("Pick the target table first".into());
        }
        let schema = schema.read(cx).value().trim().to_owned();
        match table_options(&databases, db.clone(), schema.clone(), cx) {
            Options::Ready(_) => {}
            other => return other,
        }
        let meta = databases.update(cx, |d, cx| d.metadata(db.as_deref(), cx));
        let catalog = meta.read(cx).catalog();
        let name = if schema.is_empty() {
            catalog.default_schema.clone().unwrap_or_default()
        } else {
            schema
        };
        let columns = catalog
            .schema(&name)
            .and_then(|s| s.tables.as_ref())
            .and_then(|ts| ts.iter().find(|t| t.name == table_name))
            .map(|t| t.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>());
        match columns {
            Some(cols) => Options::plain(cols),
            None => Options::Unavailable("Unknown table: it may be new (Create new table)".into()),
        }
    })
}

/// Batch sizes offered by the data tools.
pub const BATCH_SIZES: &[&str] = &["100", "500", "1000", "5000", "10000"];
/// Parallel workers offered by Data Transfer.
pub const PARALLEL: &[&str] = &["1", "2", "4", "8"];
/// Row limits offered by the Query Builder.
pub const LIMITS: &[&str] = &["10", "100", "1000", "10000"];
/// CSV delimiters (`\\t` is how the Export panel spells a tab).
pub const DELIMITERS: &[(&str, &str)] = &[
    (",", ",   comma"),
    (";", ";   semicolon (Excel in many locales)"),
    ("\\t", "\\t  tab"),
    ("|", "|   pipe"),
];
/// How NULL is written in delimited exports.
pub const NULL_TEXTS: &[(&str, &str)] = &[
    ("", "(empty)"),
    ("NULL", "NULL"),
    ("\\N", "\\N  (PostgreSQL COPY / MySQL LOAD DATA)"),
];

/// Common column types of `dialect`, for the Table Designer.
pub fn column_types(dialect: tabula_sql::Dialect) -> Source {
    use tabula_sql::Dialect;
    let types: &'static [&'static str] = match dialect {
        Dialect::Postgres => &[
            "integer",
            "bigint",
            "smallint",
            "serial",
            "bigserial",
            "numeric(12,2)",
            "real",
            "double precision",
            "boolean",
            "text",
            "varchar(255)",
            "char(1)",
            "uuid",
            "date",
            "timestamp",
            "timestamptz",
            "time",
            "interval",
            "jsonb",
            "json",
            "bytea",
            "inet",
        ],
        Dialect::MySql => &[
            "INT",
            "BIGINT",
            "SMALLINT",
            "TINYINT(1)",
            "DECIMAL(12,2)",
            "DOUBLE",
            "FLOAT",
            "BOOLEAN",
            "VARCHAR(255)",
            "TEXT",
            "MEDIUMTEXT",
            "LONGTEXT",
            "CHAR(1)",
            "DATE",
            "DATETIME",
            "TIMESTAMP",
            "TIME",
            "JSON",
            "BLOB",
            "BINARY(16)",
        ],
        _ => &["INTEGER", "REAL", "NUMERIC", "TEXT", "BLOB"],
    };
    fixed(types)
}

/// Common column defaults of `dialect`, for the Table Designer.
pub fn column_defaults(dialect: tabula_sql::Dialect) -> Source {
    use tabula_sql::Dialect;
    let values: &'static [&'static str] = match dialect {
        Dialect::Postgres => &[
            "now()",
            "CURRENT_DATE",
            "gen_random_uuid()",
            "0",
            "''",
            "true",
            "false",
            "'{}'::jsonb",
        ],
        Dialect::MySql => &["CURRENT_TIMESTAMP", "(UUID())", "0", "''", "TRUE", "FALSE"],
        _ => &["CURRENT_TIMESTAMP", "0", "''"],
    };
    fixed(values)
}

/// Schemas the server keeps for itself: listed after the user's own.
pub fn is_system_schema(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n.starts_with("pg_")
        || matches!(
            n.as_str(),
            "information_schema" | "mysql" | "performance_schema" | "sys"
        )
}

#[cfg(test)]
mod tests {
    use super::is_system_schema;

    #[test]
    fn toggling_a_list_item() {
        use super::toggle_item;
        assert_eq!(toggle_item("", "a"), "a");
        assert_eq!(toggle_item("a", "b"), "a, b");
        assert_eq!(toggle_item("a, b", "a"), "b");
        assert_eq!(toggle_item(" a ,, b ", "c"), "a, b, c");
    }

    #[test]
    fn system_schemas_are_recognised() {
        for s in [
            "pg_catalog",
            "pg_toast",
            "information_schema",
            "mysql",
            "sys",
        ] {
            assert!(is_system_schema(s), "{s}");
        }
        for s in ["public", "sales", "tabula_test", "system_logs"] {
            assert!(!is_system_schema(s), "{s}");
        }
    }
}
