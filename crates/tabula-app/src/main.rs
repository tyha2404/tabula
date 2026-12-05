//! Tabula — a fast, native database IDE.

mod ai;
mod assets;
mod bookmarks;
mod column_filter;
mod completion;
mod confirm;
mod connection_manager;
mod connections;
mod console;
mod data_tools;
mod databases;
mod ddl_viewer;
mod diagram_view;
mod edit;
mod explorer;
mod grid;
mod history;
mod inspections;
mod metadata;
mod objects;
mod pick;
mod query_builder_view;
mod results;
mod runtime;
mod server_monitor;
mod settings;
mod table_designer;
mod tools;
mod workspace;

use gpui_kit::*;
use tabula_config::Settings;
use tracing_subscriber::EnvFilter;
use tracing_subscriber::prelude::*;

use crate::workspace::Workspace;

gpui_kit::actions!(
    tabula,
    [
        RunStatement,
        RunScript,
        CancelQuery,
        NewConsole,
        CloseConsole,
        CopySelection,
        PasteRows,
        EditCell,
        CancelCellEdit,
        SubmitEdits,
        ShowHistory,
        OpenSettings,
        FormatSql,
        ExplainQuery,
        ExplainAnalyze,
        RenameSymbol,
        AskAi,
        AddBookmark,
        Quit
    ]
);

/// `cmd-` on macOS, `ctrl-` elsewhere. `KeyBinding::new` only accepts explicit
/// modifiers, not GPUI's dynamic `secondary-` alias.
macro_rules! primary {
    ($key:literal) => {
        if cfg!(target_os = "macos") {
            concat!("cmd-", $key)
        } else {
            concat!("ctrl-", $key)
        }
    };
}

/// Human-readable primary shortcut label (`Cmd+...` on macOS, `Ctrl+...` elsewhere).
#[cfg(target_os = "macos")]
macro_rules! primary_label {
    ($key:literal) => {
        concat!("Cmd+", $key)
    };
}

/// Human-readable primary shortcut label (`Cmd+...` on macOS, `Ctrl+...` elsewhere).
#[cfg(not(target_os = "macos"))]
macro_rules! primary_label {
    ($key:literal) => {
        concat!("Ctrl+", $key)
    };
}

pub(crate) use primary_label;

const USAGE: &str = "\
Tabula — a fast, native database IDE

Usage: tabula [--version] [--help]

Environment:
  TABULA_CONFIG_DIR     where settings, connections and history live
  TABULA_DATABASE_URL   connect to this URL at startup (not saved)
  RUST_LOG              log filter, e.g. `info,tabula=debug`
";

/// Log to stderr and to `tabula.log` in the state directory (a packaged app
/// has no terminal, so the file is where problems can be found).
fn init_logging() -> Option<std::path::PathBuf> {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info,tabula=debug"));
    let log_path = dirs::state_dir()
        .or_else(dirs::cache_dir)
        .map(|d| d.join("tabula").join("tabula.log"));
    let file = log_path.as_ref().and_then(|path| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        std::fs::File::create(path).ok()
    });
    let file_layer = file.map(|f| {
        tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_writer(std::sync::Mutex::new(f))
    });
    tracing_subscriber::registry()
        .with(filter)
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::stderr))
        .with(file_layer)
        .init();
    log_path
}

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("tabula {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--help" | "-h") => {
            print!("{USAGE}");
            return;
        }
        Some(other) => {
            eprintln!("tabula: unknown argument `{other}`\n\n{USAGE}");
            std::process::exit(2);
        }
        None => {}
    }
    let log_path = init_logging();
    tracing::info!(
        "Tabula {} starting (log: {})",
        env!("CARGO_PKG_VERSION"),
        log_path.map_or("stderr only".into(), |p| p.display().to_string())
    );
    let (loaded, settings_error) = Settings::load(&Settings::default_path());

    gpui_kit::application()
        .with_assets(assets::AppAssets)
        .run(move |cx| {
            gpui_kit::init(cx);

            cx.bind_keys([
                KeyBinding::new(primary!("enter"), RunStatement, Some("Workspace")),
                KeyBinding::new(primary!("shift-enter"), RunScript, Some("Workspace")),
                KeyBinding::new(primary!("."), CancelQuery, Some("Workspace")),
                KeyBinding::new(primary!("t"), NewConsole, Some("Workspace")),
                KeyBinding::new(primary!("w"), CloseConsole, Some("Workspace")),
                KeyBinding::new(primary!("alt-e"), ShowHistory, Some("Workspace")),
                KeyBinding::new(primary!(","), OpenSettings, Some("Workspace")),
                KeyBinding::new(primary!("alt-l"), FormatSql, Some("Workspace")),
                KeyBinding::new(primary!("e"), ExplainQuery, Some("Workspace")),
                KeyBinding::new(primary!("shift-e"), ExplainAnalyze, Some("Workspace")),
                KeyBinding::new("shift-f6", RenameSymbol, Some("Workspace")),
                KeyBinding::new(primary!("i"), AskAi, Some("Workspace")),
                KeyBinding::new(primary!("d"), AddBookmark, Some("Workspace")),
                KeyBinding::new(primary!("c"), CopySelection, Some("ResultGrid")),
                KeyBinding::new(primary!("v"), PasteRows, Some("ResultGrid")),
                KeyBinding::new("f2", EditCell, Some("ResultGrid")),
                KeyBinding::new(primary!("s"), SubmitEdits, Some("ResultGrid")),
                KeyBinding::new("escape", CancelCellEdit, Some("ResultGrid > Input")),
                // Quick fixes and refactorings (DataGrip's Alt+Enter).
                KeyBinding::new(
                    "alt-enter",
                    gpui_kit::component::input::ToggleCodeActions,
                    Some("Input && mode == editor"),
                ),
                // The editor binds Ctrl+. to code actions; keep it as Cancel.
                KeyBinding::new(primary!("."), CancelQuery, Some("Input && mode == editor")),
                KeyBinding::new(
                    "ctrl-space",
                    gpui_kit::component::input::ShowCompletions,
                    Some("Input && mode == editor"),
                ),
                KeyBinding::new(primary!("q"), Quit, None),
            ]);
            cx.on_action(|_: &Quit, cx| cx.quit());

            let window_state = loaded.window;
            cx.set_global(settings::AppSettings(loaded.clone()));
            if let Some(e) = settings_error.clone() {
                cx.set_global(settings::SettingsLoadError(e));
            }

            let (width, height) = window_state.map_or((1280., 800.), |w| (w.width, w.height));
            let bounds = Bounds::centered(None, size(px(width), px(height)), cx);
            let window_bounds = if window_state.is_some_and(|w| w.maximized) {
                WindowBounds::Maximized(bounds)
            } else {
                WindowBounds::Windowed(bounds)
            };
            let options = WindowOptions {
                window_bounds: Some(window_bounds),
                titlebar: Some(TitlebarOptions {
                    title: Some("Tabula".into()),
                    ..Default::default()
                }),
                window_min_size: Some(size(px(800.), px(500.))),
                app_id: Some("tabula".into()),
                ..Default::default()
            };

            gpui_kit::open_window(options, cx, |window, cx| {
                settings::apply_appearance(window, cx);
                cx.new(|cx| Workspace::new(window, cx))
            })
            .expect("failed to open the main window");
            cx.activate(true);
        });
}
