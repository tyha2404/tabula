//! The "Connections" dialog: list of saved connections on the left, the
//! editor form on the right, and Test / Save / Connect actions.

use std::path::PathBuf;
use std::time::Instant;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::searchable_list::SearchableListItem;
use gpui_kit::component::select::{Select, SelectEvent, SelectState};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IndexPath, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use tabula_core::{ConnectionConfig, DriverKind, Environment, SshAuth, SshConfig, SslMode};

use crate::connections::{self, Connections, Source, environment_color};

/// A choice in one of the form's dropdowns.
#[derive(Clone)]
pub struct Choice<T: Clone + PartialEq + 'static> {
    pub(crate) value: T,
    pub(crate) title: SharedString,
}

impl<T: Clone + PartialEq + 'static> Choice<T> {
    pub fn new(value: T, title: impl Into<SharedString>) -> Self {
        Self {
            value,
            title: title.into(),
        }
    }
}

impl<T: Clone + PartialEq + 'static> SearchableListItem for Choice<T> {
    type Value = T;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn value(&self) -> &T {
        &self.value
    }
}

fn choices<T: Clone + PartialEq + std::fmt::Display + 'static>(values: &[T]) -> Vec<Choice<T>> {
    values
        .iter()
        .map(|v| Choice::new(v.clone(), v.to_string()))
        .collect()
}

/// A database family in the Type dropdown, shown with its logo.
#[derive(Clone)]
pub struct KindChoice(DriverKind);

impl KindChoice {
    fn row(&self) -> Div {
        h_flex()
            .gap_2()
            .items_center()
            .child(crate::assets::driver_icon(self.0).size_4())
            .child(self.0.to_string())
    }
}

impl SearchableListItem for KindChoice {
    type Value = DriverKind;

    fn title(&self) -> SharedString {
        self.0.to_string().into()
    }

    fn display_title(&self) -> Option<AnyElement> {
        Some(self.row().into_any_element())
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        self.row()
    }

    fn value(&self) -> &DriverKind {
        &self.0
    }
}

fn index_of<T: PartialEq>(values: &[T], value: &T) -> Option<IndexPath> {
    values.iter().position(|v| v == value).map(IndexPath::new)
}

pub enum ManagerEvent {
    /// Connect with this configuration (password already resolved).
    Connect(ConnectionConfig),
}

enum Status {
    None,
    Busy(SharedString),
    Ok(SharedString),
    Error(SharedString),
}

pub struct ConnectionManager {
    connections: Entity<Connections>,
    /// Id of the connection being edited; `None` for a new one.
    editing: Option<String>,
    url: Entity<InputState>,
    name: Entity<InputState>,
    group: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    user: Entity<InputState>,
    password: Entity<InputState>,
    database: Entity<InputState>,
    root_cert: Entity<InputState>,
    kind: Entity<SelectState<Vec<KindChoice>>>,
    ssl_mode: Entity<SelectState<Vec<Choice<SslMode>>>>,
    environment: Entity<SelectState<Vec<Choice<Environment>>>>,
    remember_password: bool,
    read_only: bool,
    show_all_databases: bool,
    ssh_enabled: bool,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_user: Entity<InputState>,
    ssh_auth: Entity<SelectState<Vec<Choice<SshAuth>>>>,
    /// SSH password or key passphrase.
    ssh_secret: Entity<InputState>,
    ssh_key_path: Entity<InputState>,
    /// Session limits, in seconds (blank = default, `0` = off).
    statement_timeout: Entity<InputState>,
    lock_timeout: Entity<InputState>,
    idle_tx_timeout: Entity<InputState>,
    /// Extra options of the loaded connection, kept as-is on save.
    options: std::collections::BTreeMap<String, String>,
    confirm_delete: bool,
    status: Status,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<ManagerEvent> for ConnectionManager {}

impl ConnectionManager {
    pub fn new(
        connections: Entity<Connections>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = |placeholder: &str, window: &mut Window, cx: &mut Context<Self>| {
            let placeholder = placeholder.to_owned();
            cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
        };
        let kind = cx.new(|cx| {
            SelectState::new(
                DriverKind::ALL.iter().map(|k| KindChoice(*k)).collect(),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let ssl_mode = cx.new(|cx| {
            SelectState::new(
                choices(&SslMode::ALL),
                index_of(&SslMode::ALL, &SslMode::default()),
                window,
                cx,
            )
        });
        let environment = cx.new(|cx| {
            SelectState::new(
                choices(&Environment::ALL),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });

        let ssh_auth = cx.new(|cx| {
            SelectState::new(choices(&SshAuth::ALL), Some(IndexPath::new(0)), window, cx)
        });

        let subscriptions = vec![
            cx.subscribe_in(
                &ssh_auth,
                window,
                |this, _, event: &SelectEvent<Vec<Choice<SshAuth>>>, window, cx| {
                    if let SelectEvent::Confirm(Some(_)) = event {
                        this.update_ssh_placeholder(window, cx);
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &kind,
                window,
                |this, _, event: &SelectEvent<Vec<KindChoice>>, window, cx| {
                    if let SelectEvent::Confirm(Some(kind)) = event {
                        this.on_kind_changed(*kind, window, cx);
                    }
                },
            ),
            cx.observe(&connections, |_, _, cx| cx.notify()),
        ];

        let mut this = Self {
            connections,
            editing: None,
            url: input(
                "postgres://user:password@host:5432/db?sslmode=require",
                window,
                cx,
            ),
            name: input("My database", window, cx),
            group: input("(none)", window, cx),
            host: input("localhost", window, cx),
            port: input("5432", window, cx),
            user: input("user", window, cx),
            password: cx.new(|cx| InputState::new(window, cx).masked(true)),
            database: input("database", window, cx),
            root_cert: input("system certificates", window, cx),
            kind,
            ssl_mode,
            environment,
            remember_password: true,
            read_only: false,
            show_all_databases: true,
            ssh_enabled: false,
            ssh_host: input("bastion.example.com", window, cx),
            ssh_port: input("22", window, cx),
            ssh_user: input("user", window, cx),
            ssh_auth,
            ssh_secret: cx.new(|cx| InputState::new(window, cx).masked(true)),
            ssh_key_path: input("~/.ssh/id_ed25519", window, cx),
            statement_timeout: input("none", window, cx),
            lock_timeout: input("Production: 10", window, cx),
            idle_tx_timeout: input("Production: 900", window, cx),
            options: Default::default(),
            confirm_delete: false,
            status: Status::None,
            _subscriptions: subscriptions,
        };
        this.load_form(&ConnectionConfig::new(DriverKind::Postgres), window, cx);
        this
    }

    /// Prepare the dialog: edit `id`, or the first saved connection, or a new one.
    pub fn show(&mut self, id: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let id = id.or_else(|| {
            self.connections
                .read(cx)
                .list()
                .first()
                .map(|c| c.id.clone())
        });
        match id {
            Some(id) => self.edit(&id, window, cx),
            None => self.new_connection(window, cx),
        }
    }

    pub fn set_status_error(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.status = Status::Error(message.into());
        cx.notify();
    }

    fn edit(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.connections.read(cx).get(id).cloned() else {
            return;
        };
        self.editing = Some(config.id.clone());
        self.load_form(&config, window, cx);
        self.status = Status::None;
        cx.notify();
    }

    fn new_connection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.editing = None;
        self.load_form(&ConnectionConfig::new(DriverKind::Postgres), window, cx);
        self.status = Status::None;
        cx.notify();
    }

    fn load_form(&mut self, c: &ConnectionConfig, window: &mut Window, cx: &mut Context<Self>) {
        let set = |input: &Entity<InputState>,
                   value: String,
                   window: &mut Window,
                   cx: &mut Context<Self>| {
            input.update(cx, |s, cx| s.set_value(value, window, cx));
        };
        set(&self.url, String::new(), window, cx);
        set(&self.name, c.name.clone(), window, cx);
        set(&self.group, c.group.clone().unwrap_or_default(), window, cx);
        set(&self.host, c.host.clone(), window, cx);
        set(
            &self.port,
            c.port.map(|p| p.to_string()).unwrap_or_default(),
            window,
            cx,
        );
        set(&self.user, c.user.clone().unwrap_or_default(), window, cx);
        set(
            &self.password,
            c.password.clone().unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.database,
            c.database.clone().unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.root_cert,
            c.ssl_root_cert
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            window,
            cx,
        );
        self.kind.update(cx, |s, cx| {
            s.set_selected_index(index_of(&DriverKind::ALL, &c.kind), window, cx)
        });
        self.ssl_mode.update(cx, |s, cx| {
            s.set_selected_index(index_of(&SslMode::ALL, &c.ssl_mode), window, cx)
        });
        self.environment.update(cx, |s, cx| {
            s.set_selected_index(index_of(&Environment::ALL, &c.environment), window, cx)
        });
        self.remember_password = c.remember_password || c.id.is_empty();
        self.read_only = c.read_only;
        self.show_all_databases = c.show_all_databases;
        self.ssh_enabled = c.ssh.is_some();
        let ssh = c.ssh.clone().unwrap_or_default();
        set(&self.ssh_host, ssh.host.clone(), window, cx);
        set(
            &self.ssh_port,
            if ssh.port == 22 {
                String::new()
            } else {
                ssh.port.to_string()
            },
            window,
            cx,
        );
        set(&self.ssh_user, ssh.user.clone(), window, cx);
        set(
            &self.ssh_secret,
            ssh.secret.clone().unwrap_or_default(),
            window,
            cx,
        );
        set(
            &self.ssh_key_path,
            ssh.key_path
                .as_ref()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            window,
            cx,
        );
        self.ssh_auth.update(cx, |s, cx| {
            s.set_selected_index(index_of(&SshAuth::ALL, &ssh.auth), window, cx)
        });
        self.options = c.options.clone();
        for (input, key) in [
            (&self.statement_timeout, tabula_core::OPT_STATEMENT_TIMEOUT),
            (&self.lock_timeout, tabula_core::OPT_LOCK_TIMEOUT),
            (
                &self.idle_tx_timeout,
                tabula_core::OPT_IDLE_IN_TRANSACTION_TIMEOUT,
            ),
        ] {
            set(
                input,
                c.option(key).unwrap_or_default().to_owned(),
                window,
                cx,
            );
        }
        self.confirm_delete = false;
        self.update_placeholders(c.kind, c.remember_password && !c.id.is_empty(), window, cx);
    }

    fn update_placeholders(
        &mut self,
        kind: DriverKind,
        has_saved_password: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let port = kind
            .default_port()
            .map(|p| p.to_string())
            .unwrap_or_default();
        self.port
            .update(cx, |s, cx| s.set_placeholder(port, window, cx));
        let db = if kind == DriverKind::Sqlite {
            "/path/to/database.db"
        } else {
            "database"
        };
        self.database
            .update(cx, |s, cx| s.set_placeholder(db, window, cx));
        let pw = if has_saved_password {
            "•••••• (saved in keychain)"
        } else {
            ""
        };
        self.password
            .update(cx, |s, cx| s.set_placeholder(pw, window, cx));
        self.update_ssh_placeholder(window, cx);
    }

    fn selected_ssh_auth(&self, cx: &App) -> SshAuth {
        self.ssh_auth
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default()
    }

    fn update_ssh_placeholder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self.editing.is_some() && self.remember_password;
        let text = match (self.selected_ssh_auth(cx), saved) {
            (SshAuth::Agent, _) => "",
            (_, true) => "•••••• (saved in keychain)",
            (SshAuth::Key, false) => "passphrase (if the key has one)",
            (SshAuth::Password, false) => "",
        };
        self.ssh_secret
            .update(cx, |s, cx| s.set_placeholder(text, window, cx));
    }

    fn on_kind_changed(&mut self, kind: DriverKind, window: &mut Window, cx: &mut Context<Self>) {
        let has_saved = self.editing.is_some() && self.remember_password;
        self.update_placeholders(kind, has_saved, window, cx);
        if kind.is_networked() && self.host.read(cx).value().is_empty() {
            self.host
                .update(cx, |s, cx| s.set_value("localhost", window, cx));
        }
        cx.notify();
    }

    fn selected_kind(&self, cx: &App) -> DriverKind {
        self.kind
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or(DriverKind::Postgres)
    }

    /// Fill the form from the URL field.
    fn apply_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let url = self.url.read(cx).value();
        if url.trim().is_empty() {
            return;
        }
        match ConnectionConfig::from_url(&url) {
            Ok(mut parsed) => {
                let current = self.form_config(cx).ok();
                if let Some(current) = current {
                    parsed.id = current.id;
                    parsed.name = current.name;
                    parsed.group = current.group;
                    parsed.environment = current.environment;
                    parsed.read_only = current.read_only;
                }
                parsed.remember_password = self.remember_password;
                self.load_form(&parsed, window, cx);
                self.status = Status::Ok("Form filled from URL".into());
            }
            Err(e) => self.status = Status::Error(e.to_string().into()),
        }
        cx.notify();
    }

    /// Build a configuration from the form fields.
    fn form_config(&self, cx: &App) -> Result<ConnectionConfig, String> {
        let text = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let opt = |s: String| (!s.is_empty()).then_some(s);

        let kind = self.selected_kind(cx);
        let mut c = ConnectionConfig::new(kind);
        c.id = self.editing.clone().unwrap_or_default();
        c.name = text(&self.name);
        c.group = opt(text(&self.group));
        c.host = if kind.is_networked() {
            text(&self.host)
        } else {
            String::new()
        };
        let port = text(&self.port);
        c.port = if port.is_empty() || !kind.is_networked() {
            None
        } else {
            Some(port.parse().map_err(|_| format!("invalid port `{port}`"))?)
        };
        c.user = opt(text(&self.user)).filter(|_| kind.is_networked());
        let password = self.password.read(cx).value().to_string();
        c.password = (!password.is_empty()).then_some(password);
        c.remember_password = self.remember_password && kind.is_networked();
        c.database = opt(text(&self.database));
        c.ssl_mode = self
            .ssl_mode
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        c.ssl_root_cert = opt(text(&self.root_cert)).map(PathBuf::from);
        c.environment = self
            .environment
            .read(cx)
            .selected_value()
            .copied()
            .unwrap_or_default();
        c.read_only = self.read_only;
        c.show_all_databases = self.show_all_databases;
        c.options = self.options.clone();
        for (input, key, what) in [
            (
                &self.statement_timeout,
                tabula_core::OPT_STATEMENT_TIMEOUT,
                "Statement timeout",
            ),
            (
                &self.lock_timeout,
                tabula_core::OPT_LOCK_TIMEOUT,
                "Lock timeout",
            ),
            (
                &self.idle_tx_timeout,
                tabula_core::OPT_IDLE_IN_TRANSACTION_TIMEOUT,
                "Idle transaction timeout",
            ),
        ] {
            let value = text(input);
            if value.is_empty() {
                c.options.remove(key);
            } else {
                value
                    .parse::<u32>()
                    .map_err(|_| format!("{what}: enter whole seconds (0 = off)"))?;
                c.options.insert(key.to_owned(), value);
            }
        }
        if self.ssh_enabled && kind.is_networked() {
            let auth = self.selected_ssh_auth(cx);
            let port = text(&self.ssh_port);
            let secret = self.ssh_secret.read(cx).value().to_string();
            c.ssh = Some(SshConfig {
                host: text(&self.ssh_host),
                port: if port.is_empty() {
                    22
                } else {
                    port.parse()
                        .map_err(|_| format!("invalid SSH port `{port}`"))?
                },
                user: text(&self.ssh_user),
                auth,
                key_path: opt(text(&self.ssh_key_path))
                    .filter(|_| auth == SshAuth::Key)
                    .map(|p| expand_home(&p)),
                secret: (!secret.is_empty() && auth != SshAuth::Agent).then_some(secret),
            });
        }
        c.validate().map_err(|e| e.to_string())?;
        Ok(c)
    }

    fn save(&mut self, cx: &mut Context<Self>) -> Option<ConnectionConfig> {
        let config = match self.form_config(cx) {
            Ok(c) => c,
            Err(e) => {
                self.status = Status::Error(e.into());
                cx.notify();
                return None;
            }
        };
        let result = self
            .connections
            .update(cx, |c, cx| c.save(config.clone(), cx));
        match result {
            Ok(id) => {
                self.editing = Some(id.clone());
                self.status = Status::Ok(format!("Saved “{}”", config.display_name()).into());
                cx.notify();
                Some(ConnectionConfig { id, ..config })
            }
            Err(e) => {
                self.status = Status::Error(e.into());
                cx.notify();
                None
            }
        }
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = match self.form_config(cx) {
            Ok(c) => c,
            Err(e) => return self.set_status_error(e, cx),
        };
        self.status = Status::Busy(format!("Connecting to {}…", config.display_target()).into());
        cx.notify();
        let secrets = self.connections.read(cx).secrets();
        let trust = crate::settings::settings(cx).ssh.trust_new_hosts;
        cx.spawn_in(window, async move |this, cx| {
            let started = Instant::now();
            let result = match connections::resolve_password(config, secrets).await {
                Ok(config) => Source::establish(config, trust).await,
                Err(e) => Err(e),
            };
            this.update(cx, |this, cx| {
                this.status = match result {
                    Ok(ok) => {
                        let via = ok
                            .source
                            .ssh_label()
                            .map(|s| format!(" via SSH {s}"))
                            .unwrap_or_default();
                        let new_key = ok
                            .new_host_key
                            .map(|k| format!(" — new SSH host key {k} remembered"))
                            .unwrap_or_default();
                        Status::Ok(
                            format!(
                                "Connected{via}: {} ({} ms){new_key}",
                                ok.version,
                                started.elapsed().as_millis()
                            )
                            .into(),
                        )
                    }
                    Err(e) => Status::Error(e.to_string().into()),
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn connect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(config) = self.save(cx) else { return };
        let typed_password = self.password.read(cx).value().to_string();
        let secrets = self.connections.read(cx).secrets();
        cx.spawn_in(window, async move |this, cx| {
            // `save` returns the form config, typed secrets included.
            let config = ConnectionConfig {
                password: (!typed_password.is_empty()).then_some(typed_password),
                ..config
            };
            let resolved = connections::resolve_password(config, secrets).await;
            this.update(cx, |this, cx| match resolved {
                Ok(config) => cx.emit(ManagerEvent::Connect(config)),
                Err(e) => this.set_status_error(e.to_string(), cx),
            })
            .ok();
        })
        .detach();
    }

    fn duplicate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.editing.clone() else {
            return;
        };
        match self.connections.update(cx, |c, cx| c.duplicate(&id, cx)) {
            Ok(Some(new_id)) => self.edit(&new_id, window, cx),
            Ok(None) => {}
            Err(e) => self.set_status_error(e, cx),
        }
    }

    fn delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.editing.clone() else {
            return;
        };
        if !self.confirm_delete {
            self.confirm_delete = true;
            self.status = Status::Error("Click Delete again to remove this connection.".into());
            cx.notify();
            return;
        }
        match self.connections.update(cx, |c, cx| c.remove(&id, cx)) {
            Ok(()) => self.show(None, window, cx),
            Err(e) => self.set_status_error(e, cx),
        }
    }

    fn render_list(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let connections = self.connections.read(cx);
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut current_group: Option<String> = None;
        for (ix, c) in connections.list().into_iter().enumerate() {
            let group = c.group.clone().unwrap_or_default();
            if current_group.as_ref() != Some(&group) {
                if !group.is_empty() {
                    rows.push(
                        div()
                            .px_2()
                            .pt_2()
                            .text_xs()
                            .font_semibold()
                            .text_color(cx.theme().muted_foreground)
                            .child(group.to_uppercase())
                            .into_any_element(),
                    );
                }
                current_group = Some(group);
            }
            let selected = self.editing.as_deref() == Some(c.id.as_str());
            let id = c.id.clone();
            let dot = environment_color(c.environment, cx);
            rows.push(
                h_flex()
                    .id(("conn", ix))
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected, |this| this.bg(cx.theme().accent))
                    .hover(|this| this.bg(cx.theme().accent.opacity(0.6)))
                    .child(
                        div()
                            .size_2()
                            .rounded_full()
                            .flex_shrink_0()
                            .when_some(dot, |this, color| this.bg(color)),
                    )
                    .child(crate::assets::driver_icon(c.kind).size_4().flex_shrink_0())
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().text_sm().truncate().child(c.display_name()))
                            .child(
                                div()
                                    .text_xs()
                                    .truncate()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!("{} · {}", c.kind, c.display_target())),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| this.edit(&id, window, cx)))
                    .into_any_element(),
            );
        }

        v_flex()
            .w(px(240.))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_1()
                    .p_2()
                    .child(
                        Button::new("new")
                            .small()
                            .icon(IconName::Plus)
                            .label("New")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.new_connection(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("duplicate")
                            .small()
                            .ghost()
                            .icon(IconName::Copy)
                            .disabled(self.editing.is_none())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.duplicate(window, cx)),
                            ),
                    )
                    .child(
                        Button::new("delete")
                            .small()
                            .ghost()
                            .icon(IconName::Trash)
                            .disabled(self.editing.is_none())
                            .on_click(cx.listener(|this, _, window, cx| this.delete(window, cx))),
                    ),
            )
            .child(
                v_flex()
                    .id("connection-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .px_1()
                    .gap_0p5()
                    .when(rows.is_empty(), |this| {
                        this.child(
                            div()
                                .p_2()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child("No saved connections yet."),
                        )
                    })
                    .children(rows),
            )
    }

    fn render_form(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let kind = self.selected_kind(cx);
        let networked = kind.is_networked();
        let muted = cx.theme().muted_foreground;
        let field = |label: &'static str, control: AnyElement| {
            h_flex()
                .gap_3()
                .child(
                    div()
                        .w(px(110.))
                        .flex_shrink_0()
                        .text_sm()
                        .text_color(muted)
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(control))
        };

        v_flex()
            .id("connection-form")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .p_4()
            .gap_2()
            .child(field(
                "URL",
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(Input::new(&self.url).small()))
                    .child(
                        Button::new("apply-url")
                            .small()
                            .label("Fill form")
                            .on_click(
                                cx.listener(|this, _, window, cx| this.apply_url(window, cx)),
                            ),
                    )
                    .into_any_element(),
            ))
            .child(div().h_px().my_1().bg(cx.theme().border))
            .child(field(
                "Name",
                Input::new(&self.name).small().into_any_element(),
            ))
            .child(field(
                "Type",
                Select::new(&self.kind).small().into_any_element(),
            ))
            .when(networked, |this| {
                this.child(field(
                    "Host / Port",
                    h_flex()
                        .gap_2()
                        .child(div().flex_1().child(Input::new(&self.host).small()))
                        .child(div().w(px(90.)).child(Input::new(&self.port).small()))
                        .into_any_element(),
                ))
                .child(field(
                    "User",
                    Input::new(&self.user).small().into_any_element(),
                ))
                .child(field(
                    "Password",
                    v_flex()
                        .gap_1()
                        .child(Input::new(&self.password).small())
                        .child(
                            Checkbox::new("remember")
                                .small()
                                .label("Save password in the system keychain")
                                .checked(self.remember_password)
                                .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                    this.remember_password = *checked;
                                    cx.notify();
                                })),
                        )
                        .into_any_element(),
                ))
            })
            .child(field(
                if networked { "Database" } else { "File" },
                Input::new(&self.database).small().into_any_element(),
            ))
            .when(kind == DriverKind::Postgres, |this| {
                this.child(field(
                    "",
                    Checkbox::new("show-all-databases")
                        .small()
                        .label("Show all databases (the one above is opened first)")
                        .checked(self.show_all_databases)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.show_all_databases = *checked;
                            cx.notify();
                        }))
                        .into_any_element(),
                ))
            })
            .when(networked, |this| {
                this.child(field(
                    "SSL mode",
                    Select::new(&self.ssl_mode).small().into_any_element(),
                ))
                .child(field(
                    "CA certificate",
                    Input::new(&self.root_cert).small().into_any_element(),
                ))
                .child(div().h_px().my_1().bg(cx.theme().border))
                .child(field(
                    "SSH tunnel",
                    Checkbox::new("ssh-enabled")
                        .small()
                        .label("Connect through an SSH server")
                        .checked(self.ssh_enabled)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.ssh_enabled = *checked;
                            cx.notify();
                        }))
                        .into_any_element(),
                ))
                .when(self.ssh_enabled, |this| {
                    let auth = self.selected_ssh_auth(cx);
                    this.child(field(
                        "SSH host / port",
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().child(Input::new(&self.ssh_host).small()))
                            .child(div().w(px(90.)).child(Input::new(&self.ssh_port).small()))
                            .into_any_element(),
                    ))
                    .child(field(
                        "SSH user",
                        Input::new(&self.ssh_user).small().into_any_element(),
                    ))
                    .child(field(
                        "SSH auth",
                        Select::new(&self.ssh_auth).small().into_any_element(),
                    ))
                    .when(auth == SshAuth::Key, |this| {
                        this.child(field(
                            "Key file",
                            Input::new(&self.ssh_key_path).small().into_any_element(),
                        ))
                    })
                    .when(auth != SshAuth::Agent, |this| {
                        this.child(field(
                            if auth == SshAuth::Key {
                                "Passphrase"
                            } else {
                                "SSH password"
                            },
                            Input::new(&self.ssh_secret).small().into_any_element(),
                        ))
                    })
                    .child(field(
                        "",
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(
                                "Host and port above are as seen from the SSH server. \
                                 New host keys are trusted on first use and remembered.",
                            )
                            .into_any_element(),
                    ))
                })
            })
            .child(div().h_px().my_1().bg(cx.theme().border))
            .child(field(
                "Environment",
                Select::new(&self.environment).small().into_any_element(),
            ))
            .child(field(
                "Group",
                Input::new(&self.group).small().into_any_element(),
            ))
            .child(field(
                "",
                Checkbox::new("read-only")
                    .small()
                    .label("Read-only (reject writes)")
                    .checked(self.read_only)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.read_only = *checked;
                        cx.notify();
                    }))
                    .into_any_element(),
            ))
            .when(kind.is_networked(), |this| {
                let seconds = |input: &Entity<InputState>| {
                    div()
                        .w(px(140.))
                        .child(Input::new(input).small())
                        .into_any_element()
                };
                this.child(field(
                    "Statement timeout (s)",
                    seconds(&self.statement_timeout),
                ))
                .child(field("Lock timeout (s)", seconds(&self.lock_timeout)))
                .when(kind == DriverKind::Postgres, |this| {
                    this.child(field(
                        "Idle in transaction (s)",
                        seconds(&self.idle_tx_timeout),
                    ))
                })
                .child(field(
                    "",
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                            "Server-side limits for every session. Blank uses the default \
                                 (Production: lock 10 s, idle transaction 15 min); 0 turns a \
                                 limit off. The lock timeout stops an ALTER from queuing behind \
                                 a lock and stalling the application.",
                        )
                        .into_any_element(),
                ))
            })
    }

    fn render_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let busy = matches!(self.status, Status::Busy(_));
        let (text, color) = match &self.status {
            Status::None => (SharedString::default(), cx.theme().muted_foreground),
            Status::Busy(t) => (t.clone(), cx.theme().muted_foreground),
            Status::Ok(t) => (t.clone(), cx.theme().success),
            Status::Error(t) => (t.clone(), cx.theme().danger),
        };
        h_flex()
            .gap_2()
            .px_4()
            .py_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(color)
                    .child(text),
            )
            .child(
                Button::new("test")
                    .small()
                    .label("Test Connection")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.test(window, cx))),
            )
            .child(
                Button::new("save")
                    .small()
                    .label("Save")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.save(cx);
                    })),
            )
            .child(
                Button::new("connect")
                    .small()
                    .primary()
                    .label("Save & Connect")
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| this.connect(window, cx))),
            )
    }
}

impl Render for ConnectionManager {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let load_error = self.connections.read(cx).load_error.clone();
        // Leave room for the dialog's margins and title, so the action row
        // stays on screen in a small window.
        let height = (window.viewport_size().height - px(180.)).clamp(px(320.), px(620.));
        v_flex()
            .w_full()
            .h(height)
            .when_some(load_error, |this, e| {
                this.child(
                    div()
                        .px_4()
                        .py_2()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(format!("Saved connections could not be loaded: {e}")),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_list(cx))
                    .child(self.render_form(cx)),
            )
            .child(self.render_footer(cx))
    }
}

/// `~/x` → `$HOME/x`.
fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix("~/"), dirs::home_dir()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    }
}
