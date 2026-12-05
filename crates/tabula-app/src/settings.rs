//! Application settings: the global value read across the app, how it is
//! applied (theme, fonts), and the "Settings" dialog.

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, IndexPath, Sizable as _, StyledExt as _, Theme, ThemeMode, h_flex, v_flex,
};
use gpui_kit::*;
use tabula_ai::AiProvider;
use tabula_config::{AiProviderChoice, Settings, ThemeChoice};

use crate::connection_manager::Choice;

/// The settings in effect, as a GPUI global.
pub struct AppSettings(pub Settings);

impl Global for AppSettings {}

/// Why `settings.toml` could not be read at startup (defaults are in use).
pub struct SettingsLoadError(pub String);

impl Global for SettingsLoadError {}

/// The settings in effect (defaults before they are loaded).
pub fn settings(cx: &App) -> &Settings {
    static DEFAULT: std::sync::OnceLock<Settings> = std::sync::OnceLock::new();
    cx.try_global::<AppSettings>()
        .map(|s| &s.0)
        .unwrap_or_else(|| DEFAULT.get_or_init(Settings::default))
}

/// Save the current settings off the UI thread.
pub fn save_in_background(cx: &mut App) {
    let current = settings(cx).clone();
    cx.background_spawn(async move {
        if let Err(e) = current.save(&Settings::default_path()) {
            tracing::warn!("cannot save settings: {e}");
        }
    })
    .detach();
}

/// Apply theme mode and fonts.
pub fn apply_appearance(window: &mut Window, cx: &mut App) {
    let appearance = settings(cx).appearance.clone();
    let mode = match appearance.theme {
        ThemeChoice::System => ThemeMode::from(window.appearance()),
        ThemeChoice::Light => ThemeMode::Light,
        ThemeChoice::Dark => ThemeMode::Dark,
    };
    if cx.theme().mode != mode {
        Theme::change(mode, Some(window), cx);
    }
    Theme::update(cx, |theme| {
        // The light theme's input border (also the border of unchecked
        // checkboxes) is too faint to see; use a firmer gray.
        if !mode.is_dark() {
            theme.colors.input = hsla(220. / 360., 0.12, 0.72, 1.0);
        }
        theme.font_size = px(appearance.ui_font_size);
        theme.mono_font_size = px(appearance.editor_font_size);
        if appearance.editor_font_family.is_empty() {
            // The generic "monospace" is not a font name on macOS or Windows.
            theme.mono_font_family = if cfg!(target_os = "macos") {
                "Menlo"
            } else if cfg!(target_os = "windows") {
                "Consolas"
            } else {
                "DejaVu Sans Mono"
            }
            .into();
        } else {
            theme.mono_font_family = appearance.editor_font_family.clone().into();
        }
    });
    window.refresh();
}

pub enum SettingsEvent {
    /// New settings were saved and are in effect.
    Changed,
}

enum Status {
    None,
    Ok(SharedString),
    Error(SharedString),
}

/// Content of the "Settings" dialog.
/// Index, among the scrolling form's children, of the AI assistant block.
const AI_SECTION: usize = 1;

pub struct SettingsPanel {
    theme: Entity<SelectState<Vec<Choice<ThemeChoice>>>>,
    ui_font_size: Entity<InputState>,
    editor_font_size: Entity<InputState>,
    editor_font_family: Entity<InputState>,
    open_table_limit: Entity<InputState>,
    max_result_rows: Entity<InputState>,
    transaction_warn_minutes: Entity<InputState>,
    ai_provider: Entity<SelectState<Vec<Choice<AiProviderChoice>>>>,
    ai_model: Entity<InputState>,
    ai_effort: Entity<SelectState<Vec<Choice<&'static str>>>>,
    ai_base_url: Entity<InputState>,
    ai_key: Entity<InputState>,
    /// Whether an AI key is in the keychain (`None` while checking).
    ai_key_saved: Option<bool>,
    draft: Settings,
    status: Status,
    scroll: ScrollHandle,
}

impl EventEmitter<SettingsEvent> for SettingsPanel {}

impl SettingsPanel {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = cx.new(|cx| {
            let items = ThemeChoice::ALL
                .iter()
                .map(|t| Choice::new(*t, t.to_string()))
                .collect();
            SelectState::new(items, Some(IndexPath::new(0)), window, cx)
        });
        let input = |placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_owned();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let ai_provider = cx.new(|cx| {
            let items = AiProviderChoice::ALL
                .iter()
                .map(|p| Choice::new(*p, crate::ai::provider_from_choice(*p).label()))
                .collect();
            SelectState::new(items, Some(IndexPath::new(0)), window, cx)
        });
        let ai_effort = cx.new(|cx| {
            let items = AI_EFFORTS
                .iter()
                .map(|e| Choice::new(*e, e.to_string()))
                .collect();
            SelectState::new(items, Some(IndexPath::new(1)), window, cx)
        });
        let ai_key = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder(AiProvider::Anthropic.key_placeholder())
        });
        let mut this = Self {
            ai_provider: ai_provider.clone(),
            ai_model: input(tabula_ai::DEFAULT_MODEL, window, cx),
            ai_effort,
            ai_base_url: input("default provider URL", window, cx),
            ai_key,
            ai_key_saved: None,
            theme,
            ui_font_size: input("14", window, cx),
            editor_font_size: input("13", window, cx),
            editor_font_family: input("platform default", window, cx),
            open_table_limit: input("500", window, cx),
            max_result_rows: input("0 = no limit", window, cx),
            transaction_warn_minutes: input("0 = never", window, cx),
            draft: Settings::default(),
            status: Status::None,
            scroll: ScrollHandle::new(),
        };
        cx.subscribe_in(
            &ai_provider,
            window,
            |this, _, event: &SelectEvent<Vec<Choice<AiProviderChoice>>>, window, cx| {
                if let SelectEvent::Confirm(Some(choice)) = event {
                    let provider = crate::ai::provider_from_choice(*choice);
                    let cur_model = this.ai_model.read(cx).value().trim().to_string();
                    let is_other_default = AiProvider::ALL
                        .iter()
                        .any(|p| *p != provider && p.default_model() == cur_model);
                    if cur_model.is_empty() || is_other_default {
                        this.ai_model.update(cx, |i, cx| {
                            i.set_value(provider.default_model(), window, cx);
                        });
                    }
                    this.ai_key_saved = None;
                    this.check_ai_key(cx);
                    cx.notify();
                }
            },
        )
        .detach();
        this.load(settings(cx).clone(), window, cx);
        this.check_ai_key(cx);
        this
    }

    fn selected_ai_provider(&self, cx: &App) -> AiProvider {
        let choice = self
            .ai_provider
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        crate::ai::provider_from_choice(choice)
    }

    fn check_ai_key(&mut self, cx: &mut Context<Self>) {
        let provider = self.selected_ai_provider(cx);
        cx.spawn(async move |this, cx| {
            let saved = crate::runtime::blocking(move || crate::ai::stored_key(provider).is_some())
                .await
                .unwrap_or(false);
            this.update(cx, |this, cx| {
                this.ai_key_saved = Some(saved);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Store (or, with an empty field, delete) the AI key in the keychain.
    fn save_ai_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let provider = self.selected_ai_provider(cx);
        let key = self.ai_key.read(cx).value().trim().to_string();
        self.ai_key.update(cx, |i, cx| i.set_value("", window, cx));
        cx.spawn(async move |this, cx| {
            let saved = !key.is_empty();
            let result = crate::runtime::blocking(move || crate::ai::store_key(provider, &key))
                .await
                .and_then(|r| r.map_err(tabula_core::Error::Connect));
            this.update(cx, |this, cx| {
                match result {
                    Ok(()) => {
                        this.ai_key_saved = Some(saved);
                        this.status = Status::Ok(
                            if saved {
                                "API key saved in the keychain"
                            } else {
                                "API key removed"
                            }
                            .into(),
                        );
                    }
                    Err(e) => this.status = Status::Error(e.to_string().into()),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Fill the form with the settings in effect, scrolled to the top.
    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.load(settings(cx).clone(), window, cx);
        self.status = Status::None;
        self.scroll.set_offset(gpui_kit::point(px(0.), px(0.)));
        cx.notify();
    }

    /// Like [`Self::show`], scrolled to the AI assistant section.
    pub fn show_ai(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.show(window, cx);
        self.scroll.scroll_to_top_of_item(AI_SECTION);
    }

    fn load(&mut self, s: Settings, window: &mut Window, cx: &mut Context<Self>) {
        let set = |input: &Entity<InputState>, value: String, window: &mut Window, cx: &mut App| {
            input.update(cx, |i, cx| i.set_value(value, window, cx));
        };
        set(
            &self.ui_font_size,
            fmt_num(s.appearance.ui_font_size),
            window,
            cx,
        );
        set(
            &self.editor_font_size,
            fmt_num(s.appearance.editor_font_size),
            window,
            cx,
        );
        set(
            &self.editor_font_family,
            s.appearance.editor_font_family.clone(),
            window,
            cx,
        );
        set(
            &self.open_table_limit,
            s.query.open_table_limit.to_string(),
            window,
            cx,
        );
        set(
            &self.max_result_rows,
            s.query.max_result_rows.to_string(),
            window,
            cx,
        );
        set(
            &self.transaction_warn_minutes,
            s.query.transaction_warn_minutes.to_string(),
            window,
            cx,
        );
        let provider = AiProviderChoice::ALL
            .iter()
            .position(|p| *p == s.ai.provider)
            .map(IndexPath::new);
        self.ai_provider
            .update(cx, |t, cx| t.set_selected_index(provider, window, cx));
        set(&self.ai_model, s.ai.model.clone(), window, cx);
        set(&self.ai_base_url, s.ai.base_url.clone(), window, cx);
        let effort = AI_EFFORTS
            .iter()
            .position(|e| *e == s.ai.effort)
            .map(IndexPath::new);
        self.ai_effort
            .update(cx, |t, cx| t.set_selected_index(effort, window, cx));
        let ix = ThemeChoice::ALL
            .iter()
            .position(|t| *t == s.appearance.theme)
            .map(IndexPath::new);
        self.theme
            .update(cx, |t, cx| t.set_selected_index(ix, window, cx));
        self.draft = s;
    }

    /// Read the form into a full `Settings`.
    fn collect(&self, cx: &App) -> Result<Settings, String> {
        let text = |i: &Entity<InputState>| i.read(cx).value().trim().to_string();
        let number = |i: &Entity<InputState>, what: &str| -> Result<f32, String> {
            text(i)
                .parse::<f32>()
                .ok()
                .filter(|v| v.is_finite() && *v > 0.0)
                .ok_or_else(|| format!("{what}: enter a number"))
        };
        let mut s = self.draft.clone();
        s.appearance.theme = self
            .theme
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        s.appearance.ui_font_size = number(&self.ui_font_size, "UI font size")?;
        s.appearance.editor_font_size = number(&self.editor_font_size, "Editor font size")?;
        s.appearance.editor_font_family = text(&self.editor_font_family);
        s.query.open_table_limit = text(&self.open_table_limit)
            .parse()
            .map_err(|_| "Open table limit: enter a whole number".to_string())?;
        s.query.max_result_rows = text(&self.max_result_rows)
            .parse()
            .map_err(|_| "Max rows in a result: enter a whole number".to_string())?;
        s.query.transaction_warn_minutes = text(&self.transaction_warn_minutes)
            .parse()
            .map_err(|_| "Warn about open transactions: enter whole minutes".to_string())?;
        s.ai.provider = self
            .ai_provider
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        s.ai.model = text(&self.ai_model);
        s.ai.base_url = text(&self.ai_base_url);
        s.ai.effort = self
            .ai_effort
            .read(cx)
            .selected_value()
            .map(|e| e.to_string())
            .unwrap_or_default();
        // Keep the window size recorded since the dialog opened.
        s.window = settings(cx).window;
        Ok(s.sanitized())
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.collect(cx) {
            Ok(new) => {
                cx.set_global(AppSettings(new.clone()));
                save_in_background(cx);
                apply_appearance(window, cx);
                self.load(new, window, cx);
                self.status = Status::Ok("Saved".into());
                cx.emit(SettingsEvent::Changed);
            }
            Err(e) => self.status = Status::Error(e.into()),
        }
        cx.notify();
    }

    fn reset(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let defaults = Settings {
            window: settings(cx).window,
            ..Settings::default()
        };
        self.load(defaults, window, cx);
        self.status = Status::Ok("Defaults loaded — press Save to apply".into());
        cx.notify();
    }

    fn checkbox(
        &self,
        id: &'static str,
        label: &'static str,
        checked: bool,
        update: fn(&mut Settings, bool),
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        Checkbox::new(id)
            .small()
            .label(label)
            .checked(checked)
            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                update(&mut this.draft, *checked);
                cx.notify();
            }))
    }
}

const AI_EFFORTS: [&str; 3] = ["low", "medium", "high"];

fn fmt_num(v: f32) -> String {
    if v.fract() == 0.0 {
        format!("{v:.0}")
    } else {
        v.to_string()
    }
}

impl Render for SettingsPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Shrink with a small window so the dialog's buttons stay on screen.
        let height = (window.viewport_size().height - px(240.)).clamp(px(240.), px(500.));
        let muted = cx.theme().muted_foreground;
        let d = self.draft.clone();
        let section = |title: &'static str| {
            div()
                .pt_2()
                .text_xs()
                .font_semibold()
                .text_color(muted)
                .child(title)
        };
        let field = |label: &'static str, control: AnyElement| {
            h_flex()
                .gap_3()
                .child(
                    div()
                        .w(px(150.))
                        .flex_shrink_0()
                        .text_sm()
                        .text_color(muted)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(control))
        };
        let (status, color) = match &self.status {
            Status::None => (SharedString::default(), muted),
            Status::Ok(t) => (t.clone(), cx.theme().success),
            Status::Error(t) => (t.clone(), cx.theme().danger),
        };

        v_flex()
            .w_full()
            .gap_2()
            .child(
                v_flex()
                    .id("settings-form")
                    .h(height)
                    .overflow_y_scroll()
                    .gap_2()
                    .pr_2()
                    .track_scroll(&self.scroll)
                    .child(
                        v_flex()
                            .gap_2()
                            .child(section("APPEARANCE"))
                            .child(field(
                                "Theme",
                                Select::new(&self.theme).small().into_any_element(),
                            ))
                            .child(field(
                                "UI font size",
                                div()
                                    .w(px(100.))
                                    .child(Input::new(&self.ui_font_size).small())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "Editor font size",
                                div()
                                    .w(px(100.))
                                    .child(Input::new(&self.editor_font_size).small())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "Editor font",
                                Input::new(&self.editor_font_family)
                                    .small()
                                    .into_any_element(),
                            ))
                            .child(section("EDITOR"))
                            .child(field(
                                "",
                                v_flex()
                                    .gap_1()
                                    .child(self.checkbox(
                                        "line-numbers",
                                        "Show line numbers",
                                        d.editor.line_numbers,
                                        |s, v| s.editor.line_numbers = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "soft-wrap",
                                        "Wrap long lines",
                                        d.editor.soft_wrap,
                                        |s, v| s.editor.soft_wrap = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "auto-complete",
                                        "Show completions while typing (Ctrl+Space always works)",
                                        d.editor.auto_complete,
                                        |s, v| s.editor.auto_complete = v,
                                        cx,
                                    ))
                                    .into_any_element(),
                            ))
                            .child(section("QUERIES"))
                            .child(field(
                                "Open table limit",
                                div()
                                    .w(px(100.))
                                    .child(Input::new(&self.open_table_limit).small())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "Max rows in a result",
                                div()
                                    .w(px(100.))
                                    .child(Input::new(&self.max_result_rows).small())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "Warn about transactions open (min)",
                                div()
                                    .w(px(100.))
                                    .child(Input::new(&self.transaction_warn_minutes).small())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "",
                                v_flex()
                                    .gap_1()
                                    .child(self.checkbox(
                                        "confirm-dangerous",
                                        "Confirm UPDATE/DELETE without WHERE, DROP, TRUNCATE",
                                        d.query.confirm_dangerous,
                                        |s, v| s.query.confirm_dangerous = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "confirm-production",
                                        "Confirm every write on Production connections",
                                        d.query.confirm_production_writes,
                                        |s, v| s.query.confirm_production_writes = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "manual-tx",
                                        "New consoles use manual transactions",
                                        d.query.manual_transactions,
                                        |s, v| s.query.manual_transactions = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "tables-as-console",
                                        "Open tables as a console (SQL editor above the grid)",
                                        d.query.open_tables_as_console,
                                        |s, v| s.query.open_tables_as_console = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "auto-count",
                                        "Count all rows (COUNT(*)) when paging on the server",
                                        d.query.auto_count_rows,
                                        |s, v| s.query.auto_count_rows = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "detect-concurrent",
                                        "Detect concurrent changes when saving edited rows",
                                        d.query.detect_concurrent_changes,
                                        |s, v| s.query.detect_concurrent_changes = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "history",
                                        "Record executed statements in Query History",
                                        d.history.enabled,
                                        |s, v| s.history.enabled = v,
                                        cx,
                                    ))
                                    .into_any_element(),
                            ))
                            .child(section("SSH"))
                            .child(field(
                                "",
                                self.checkbox(
                                    "trust-new-hosts",
                                    "Trust and remember SSH hosts seen for the first time",
                                    d.ssh.trust_new_hosts,
                                    |s, v| s.ssh.trust_new_hosts = v,
                                    cx,
                                )
                                .into_any_element(),
                            )),
                    )
                    // Child 1 (AI_SECTION): Open Settings from the assistant scrolls here.
                    .child(
                        v_flex()
                            .gap_2()
                            .child(section("AI ASSISTANT"))
                            .child(field(
                                "",
                                v_flex()
                                    .gap_1()
                                    .child(self.checkbox(
                                        "ai-enabled",
                                        "Enable the AI assistant",
                                        d.ai.enabled,
                                        |s, v| s.ai.enabled = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "ai-schema",
                                        "Send table and column names as context (never row data)",
                                        d.ai.send_schema,
                                        |s, v| s.ai.send_schema = v,
                                        cx,
                                    ))
                                    .child(self.checkbox(
                                        "ai-production",
                                        "Allow the assistant on Production connections",
                                        d.ai.allow_production,
                                        |s, v| s.ai.allow_production = v,
                                        cx,
                                    ))
                                    .into_any_element(),
                            ))
                            .child(field(
                                "Provider",
                                div()
                                    .w(px(240.))
                                    .child(Select::new(&self.ai_provider).small())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "Model",
                                Input::new(&self.ai_model).small().into_any_element(),
                            ))
                            .child(field(
                                "Effort",
                                div()
                                    .w(px(140.))
                                    .child(Select::new(&self.ai_effort).small())
                                    .into_any_element(),
                            ))
                            .child(field(
                                "Base URL",
                                Input::new(&self.ai_base_url).small().into_any_element(),
                            ))
                            .child(field(
                                "API key",
                                h_flex()
                                    .gap_2()
                                    .child(div().flex_1().child(Input::new(&self.ai_key).small()))
                                    .child(
                                        Button::new("save-ai-key")
                                            .small()
                                            .label("Save key")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.save_ai_key(window, cx)
                                            })),
                                    )
                                    .child(div().text_xs().text_color(muted).child({
                                        let requires_key =
                                            self.selected_ai_provider(cx).requires_api_key();
                                        match self.ai_key_saved {
                                            None => "",
                                            Some(true) => "a key is saved",
                                            Some(false) if !requires_key => {
                                                "optional (not needed locally)"
                                            }
                                            Some(false) => "no key saved",
                                        }
                                    }))
                                    .into_any_element(),
                            )),
                    )
                    .child(section("ABOUT"))
                    .child(div().text_xs().text_color(muted).child(format!(
                        "Tabula {} · settings in {}",
                        env!("CARGO_PKG_VERSION"),
                        tabula_config::config_dir().display()
                    ))),
            )
            .child(
                h_flex()
                    .gap_2()
                    .pt_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(div().flex_1().text_sm().text_color(color).child(status))
                    .child(
                        Button::new("reset-settings")
                            .small()
                            .ghost()
                            .label("Reset to defaults")
                            .on_click(cx.listener(|this, _, window, cx| this.reset(window, cx))),
                    )
                    .child(
                        Button::new("save-settings")
                            .small()
                            .primary()
                            .label("Save")
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    ),
            )
    }
}
