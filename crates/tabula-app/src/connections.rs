//! Saved connections shared by the toolbar and the connection manager, plus
//! the logic to open a connection (password lookup, SSH tunnel, driver).

use std::ops::Deref;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;
use tabula_config::{ConnectionStore, KeyringSecrets, SecretStore, ssh_secret_key};
use tabula_core::{Connection, ConnectionConfig, Environment, Error, SshAuth};
use tabula_drivers::ssh::{Tunnel, TunnelOptions};

use crate::runtime;

/// App-wide model of saved connections. Observe it to react to changes.
pub struct Connections {
    store: ConnectionStore,
    secrets: Arc<dyn SecretStore>,
    /// Why the file could not be loaded, if it could not.
    pub load_error: Option<String>,
}

impl Connections {
    pub fn load() -> Self {
        let (store, load_error) = match ConnectionStore::load_default() {
            Ok(store) => (store, None),
            Err(e) => {
                tracing::error!("{e}");
                (ConnectionStore::in_memory(), Some(e.to_string()))
            }
        };
        Self {
            store,
            secrets: Arc::new(KeyringSecrets::new()),
            load_error,
        }
    }

    pub fn list(&self) -> Vec<&ConnectionConfig> {
        self.store.list()
    }

    pub fn get(&self, id: &str) -> Option<&ConnectionConfig> {
        self.store.get(id)
    }

    pub fn secrets(&self) -> Arc<dyn SecretStore> {
        self.secrets.clone()
    }

    /// Save a connection to disk. The password and SSH secret, when given
    /// and `remember_password` is set, go to the keychain in the background.
    pub fn save(
        &mut self,
        config: ConnectionConfig,
        cx: &mut Context<Self>,
    ) -> Result<String, String> {
        let password = config.password.clone();
        let ssh_secret = config.ssh.as_ref().and_then(|s| s.secret.clone());
        let has_ssh = config.ssh.is_some();
        let remember = config.remember_password;
        let id = self.store.upsert(config);
        self.store.save().map_err(|e| e.to_string())?;

        let secrets = self.secrets.clone();
        let key = id.clone();
        cx.background_spawn(async move {
            let result = runtime::blocking(move || {
                let store = |key: &str, value: Option<String>, keep: bool| match (remember, value) {
                    (true, Some(v)) if !v.is_empty() => secrets.set(key, &v),
                    (true, _) if keep => Ok(()), // keep the stored secret
                    _ => secrets.delete(key),
                };
                store(&key, password, true)?;
                store(&ssh_secret_key(&key), ssh_secret, has_ssh)
            })
            .await;
            match result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::warn!("{e}"),
                Err(e) => tracing::warn!("{e}"),
            }
        })
        .detach();
        cx.notify();
        Ok(id)
    }

    pub fn duplicate(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Result<Option<String>, String> {
        let new_id = self.store.duplicate(id);
        self.store.save().map_err(|e| e.to_string())?;
        cx.notify();
        Ok(new_id)
    }

    pub fn remove(&mut self, id: &str, cx: &mut Context<Self>) -> Result<(), String> {
        self.store.remove(id);
        self.store.save().map_err(|e| e.to_string())?;
        let secrets = self.secrets.clone();
        let key = id.to_owned();
        cx.background_spawn(async move {
            let _ = runtime::blocking(move || {
                let _ = secrets.delete(&ssh_secret_key(&key));
                secrets.delete(&key)
            })
            .await;
        })
        .detach();
        cx.notify();
        Ok(())
    }
}

/// Fill in remembered secrets (database password, SSH password or key
/// passphrase) from the keychain when none was typed.
pub async fn resolve_password(
    mut config: ConnectionConfig,
    secrets: Arc<dyn SecretStore>,
) -> Result<ConnectionConfig, Error> {
    if !config.remember_password || config.id.is_empty() || !config.kind.is_networked() {
        return Ok(config);
    }
    let typed = |s: &Option<String>| s.as_deref().is_some_and(|p| !p.is_empty());
    let need_password = !typed(&config.password);
    let need_ssh = config
        .ssh
        .as_ref()
        .is_some_and(|s| s.auth != SshAuth::Agent && !typed(&s.secret));
    if !need_password && !need_ssh {
        return Ok(config);
    }
    let id = config.id.clone();
    let (password, ssh_secret) = runtime::blocking(move || -> Result<_, String> {
        let password = if need_password {
            secrets.get(&id)?
        } else {
            None
        };
        let ssh = if need_ssh {
            secrets.get(&ssh_secret_key(&id))?
        } else {
            None
        };
        Ok((password, ssh))
    })
    .await?
    .map_err(Error::Config)?;
    if need_password {
        config.password = password;
    }
    if let Some(ssh) = config.ssh.as_mut().filter(|_| need_ssh) {
        ssh.secret = ssh_secret;
    }
    Ok(config)
}

/// The active data source: its configuration (with secrets, memory only)
/// and the SSH tunnel that every session to it shares.
pub struct Source {
    config: ConnectionConfig,
    tunnel: tokio::sync::Mutex<Option<Arc<Tunnel>>>,
    /// Accept SSH hosts seen for the first time (from Settings).
    trust_new_hosts: bool,
}

/// What [`Source::establish`] returns.
pub struct Established {
    pub source: Arc<Source>,
    pub conn: Arc<dyn Connection>,
    pub version: String,
    /// Fingerprint of an SSH host key seen (and remembered) for the first time.
    pub new_host_key: Option<String>,
}

impl Deref for Source {
    type Target = ConnectionConfig;

    fn deref(&self) -> &ConnectionConfig {
        &self.config
    }
}

impl Source {
    /// Validate, open the SSH tunnel if configured, and open a first session.
    pub async fn establish(
        config: ConnectionConfig,
        trust_new_hosts: bool,
    ) -> Result<Established, Error> {
        config.validate()?;
        let source = Arc::new(Source {
            config,
            tunnel: tokio::sync::Mutex::new(None),
            trust_new_hosts,
        });
        let opened = source.clone();
        let (conn, version, new_host_key) = runtime::run(async move {
            let (tunnel, new_host_key) = opened.tunnel().await?;
            let conn = tabula_drivers::connect(&opened.config, tunnel).await?;
            let version = conn.server_version().await?;
            Ok::<_, Error>((conn, version, new_host_key))
        })
        .await?;
        Ok(Established {
            source,
            conn,
            version,
            new_host_key,
        })
    }

    /// Open another session (for a console). Reopens the tunnel if the SSH
    /// session dropped since.
    pub async fn open(self: &Arc<Self>) -> Result<(Arc<dyn Connection>, String), Error> {
        let this = self.clone();
        runtime::run(async move {
            let (tunnel, _) = this.tunnel().await?;
            let conn = tabula_drivers::connect(&this.config, tunnel).await?;
            let version = conn.server_version().await?;
            Ok((conn, version))
        })
        .await
    }

    /// Open a session on another database of the same server (`None`: the
    /// configured one). PostgreSQL needs one session per database.
    pub async fn open_database(
        self: &Arc<Self>,
        database: Option<String>,
    ) -> Result<(Arc<dyn Connection>, String), Error> {
        let Some(database) = database.filter(|d| self.config.database.as_ref() != Some(d)) else {
            return self.open().await;
        };
        let this = self.clone();
        runtime::run(async move {
            let (tunnel, _) = this.tunnel().await?;
            let mut config = this.config.clone();
            config.database = Some(database);
            let conn = tabula_drivers::connect(&config, tunnel).await?;
            let version = conn.server_version().await?;
            Ok((conn, version))
        })
        .await
    }

    /// `user@host` of the SSH server, when tunnelled.
    pub fn ssh_label(&self) -> Option<String> {
        self.config.ssh.as_ref().map(|s| s.display_target())
    }

    /// The live tunnel (opening it when needed) and, when it was just
    /// opened to a new host, that host's key fingerprint.
    async fn tunnel(&self) -> Result<(Option<Arc<Tunnel>>, Option<String>), Error> {
        let Some(ssh) = &self.config.ssh else {
            return Ok((None, None));
        };
        let mut slot = self.tunnel.lock().await;
        if let Some(tunnel) = slot.as_ref().filter(|t| !t.is_closed()) {
            return Ok((Some(tunnel.clone()), None));
        }
        let options = TunnelOptions {
            known_hosts: Some(tabula_config::config_dir().join("known_hosts")),
            use_user_known_hosts: true,
            trust_new_hosts: self.trust_new_hosts,
            connect_timeout: Duration::from_secs(
                self.config
                    .option("connect_timeout")
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(15),
            ),
        };
        let host = self.config.host.clone();
        let port = self.config.port_or_default().unwrap_or_default();
        let tunnel = Arc::new(Tunnel::open(ssh, &host, port, &options).await?);
        let new_host_key = tunnel.new_host_key().map(str::to_owned);
        *slot = Some(tunnel.clone());
        Ok((Some(tunnel), new_host_key))
    }
}

/// Accent color for an environment, if it has one.
pub fn environment_color(env: Environment, cx: &App) -> Option<Hsla> {
    let theme = cx.theme();
    match env {
        Environment::None => None,
        Environment::Development => Some(theme.success),
        Environment::Staging => Some(theme.warning),
        Environment::Production => Some(theme.danger),
    }
}
