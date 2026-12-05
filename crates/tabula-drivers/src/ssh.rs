//! SSH tunnels: local port forwarding through an SSH server, so a database
//! that is only reachable from a bastion host can be used as if it were local.
//!
//! A [`Tunnel`] listens on `127.0.0.1:<random port>` and forwards every
//! accepted socket over one SSH session (`direct-tcpip` channels). Drivers
//! connect to that local port through [`ConnectionConfig::socket_override`]
//! and keep verifying TLS against the real database host name.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use russh::client::{self, Handle};
use russh::keys::agent::client::AgentClient;
use russh::keys::{HashAlg, PrivateKeyWithHashAlg, PublicKeyOrCertificate};
use tabula_core::{
    CancelHandle, ColumnInfo, Connection, ConnectionConfig, DriverKind, Error, QueryStream, Result,
    SshAuth, SshConfig, TableInfo, Value,
};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// How a tunnel checks host keys and how long it waits.
#[derive(Debug, Clone)]
pub struct TunnelOptions {
    /// Tabula's own known_hosts file: checked after `~/.ssh/known_hosts`, and
    /// where keys of new hosts are remembered (trust on first use). `None`
    /// rejects hosts that are not in `~/.ssh/known_hosts`.
    pub known_hosts: Option<PathBuf>,
    /// Also consult `~/.ssh/known_hosts` (read-only).
    pub use_user_known_hosts: bool,
    /// Accept and remember hosts seen for the first time. When off, only
    /// hosts already in a known_hosts file are accepted.
    pub trust_new_hosts: bool,
    pub connect_timeout: Duration,
}

impl Default for TunnelOptions {
    fn default() -> Self {
        Self {
            known_hosts: None,
            use_user_known_hosts: true,
            trust_new_hosts: true,
            connect_timeout: Duration::from_secs(15),
        }
    }
}

/// A live SSH session forwarding a local port to `target_host:target_port`.
pub struct Tunnel {
    local: SocketAddr,
    session: Arc<Handle<HostKeyCheck>>,
    accept_task: JoinHandle<()>,
    runtime: tokio::runtime::Handle,
    ssh_target: String,
    new_host_key: Option<String>,
}

impl Tunnel {
    /// Connect and authenticate to the SSH server, then start forwarding.
    /// Must be called inside a Tokio runtime.
    pub async fn open(
        ssh: &SshConfig,
        target_host: &str,
        target_port: u16,
        options: &TunnelOptions,
    ) -> Result<Self> {
        ssh.validate()?;
        let config = Arc::new(client::Config {
            inactivity_timeout: None,
            keepalive_interval: Some(Duration::from_secs(30)),
            keepalive_max: 3,
            ..Default::default()
        });
        let check = HostKeyCheck {
            host: ssh.host.clone(),
            port: ssh.port,
            known_hosts: options.known_hosts.clone(),
            use_user_known_hosts: options.use_user_known_hosts,
            trust_new_hosts: options.trust_new_hosts,
            outcome: Arc::new(Mutex::new(HostKeyOutcome::default())),
        };
        let outcome = check.outcome.clone();

        let connect = client::connect(config, (ssh.host.as_str(), ssh.port), check);
        let mut handle = match tokio::time::timeout(options.connect_timeout, connect).await {
            Err(_) => {
                return Err(Error::Connect(format!(
                    "SSH connection to {} timed out",
                    ssh.display_target()
                )));
            }
            Ok(Err(e)) => {
                let rejected = outcome.lock().expect("lock").rejected.take();
                return Err(Error::Connect(
                    rejected.unwrap_or_else(|| format!("SSH {}: {e}", ssh.display_target())),
                ));
            }
            Ok(Ok(handle)) => handle,
        };
        authenticate(&mut handle, ssh).await?;

        let listener = TcpListener::bind(("127.0.0.1", 0))
            .await
            .map_err(|e| Error::Connect(format!("cannot open the local tunnel port: {e}")))?;
        let local = listener
            .local_addr()
            .map_err(|e| Error::Connect(e.to_string()))?;
        let session = Arc::new(handle);
        let accept_task = tokio::spawn(accept_loop(
            listener,
            session.clone(),
            target_host.to_owned(),
            target_port,
        ));
        tracing::info!(
            "SSH tunnel {local} -> {} -> {target_host}:{target_port}",
            ssh.display_target()
        );
        let new_host_key = outcome.lock().expect("lock").learned.take();
        Ok(Self {
            local,
            session,
            accept_task,
            runtime: tokio::runtime::Handle::current(),
            ssh_target: ssh.display_target(),
            new_host_key,
        })
    }

    /// Local end of the tunnel.
    pub fn local_addr(&self) -> SocketAddr {
        self.local
    }

    /// Whether the SSH session has ended (network loss, server restart...).
    pub fn is_closed(&self) -> bool {
        self.session.is_closed() || self.accept_task.is_finished()
    }

    /// `user@host` of the SSH server.
    pub fn ssh_target(&self) -> &str {
        &self.ssh_target
    }

    /// SHA-256 fingerprint of the server's host key if it was seen for the
    /// first time (and remembered) when this tunnel opened.
    pub fn new_host_key(&self) -> Option<&str> {
        self.new_host_key.as_deref()
    }
}

impl Drop for Tunnel {
    fn drop(&mut self) {
        self.accept_task.abort();
        let session = self.session.clone();
        self.runtime.spawn(async move {
            let _ = session
                .disconnect(russh::Disconnect::ByApplication, "", "en")
                .await;
        });
    }
}

async fn accept_loop(
    listener: TcpListener,
    session: Arc<Handle<HostKeyCheck>>,
    host: String,
    port: u16,
) {
    loop {
        let (mut socket, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(e) => {
                tracing::warn!("SSH tunnel accept failed: {e}");
                continue;
            }
        };
        if session.is_closed() {
            tracing::warn!("SSH session closed; tunnel stops accepting");
            return;
        }
        let session = session.clone();
        let host = host.clone();
        tokio::spawn(async move {
            let channel = match session
                .channel_open_direct_tcpip(
                    host.as_str(),
                    port.into(),
                    peer.ip().to_string(),
                    peer.port().into(),
                )
                .await
            {
                Ok(channel) => channel,
                Err(e) => {
                    tracing::warn!("SSH server refused to forward to {host}:{port}: {e}");
                    return;
                }
            };
            let mut remote = channel.into_stream();
            if let Err(e) = tokio::io::copy_bidirectional(&mut socket, &mut remote).await {
                tracing::debug!("SSH tunnel stream ended: {e}");
            }
        });
    }
}

async fn authenticate(handle: &mut Handle<HostKeyCheck>, ssh: &SshConfig) -> Result<()> {
    let ssh_err = |e: russh::Error| Error::Connect(format!("SSH: {e}"));
    let secret = ssh.secret.clone().filter(|s| !s.is_empty());
    let accepted = match ssh.auth {
        SshAuth::Password => handle
            .authenticate_password(ssh.user.clone(), secret.unwrap_or_default())
            .await
            .map_err(ssh_err)?
            .success(),
        SshAuth::Key => {
            let path = ssh.key_path.as_deref().unwrap_or(Path::new(""));
            let key = russh::keys::load_secret_key(path, secret.as_deref()).map_err(|e| {
                let hint = match e {
                    russh::keys::Error::KeyIsEncrypted => {
                        " (the key is encrypted: enter its passphrase)".to_string()
                    }
                    _ => String::new(),
                };
                Error::Connect(format!("cannot load SSH key {}: {e}{hint}", path.display()))
            })?;
            let hash = rsa_hash(handle).await;
            handle
                .authenticate_publickey(
                    ssh.user.clone(),
                    PrivateKeyWithHashAlg::new(Arc::new(key), hash),
                )
                .await
                .map_err(ssh_err)?
                .success()
        }
        SshAuth::Agent => {
            let mut agent = AgentClient::connect_env().await.map_err(|e| {
                Error::Connect(format!("cannot reach the SSH agent (SSH_AUTH_SOCK): {e}"))
            })?;
            let identities = agent
                .request_identities()
                .await
                .map_err(|e| Error::Connect(format!("SSH agent: {e}")))?;
            if identities.is_empty() {
                return Err(Error::Connect("the SSH agent holds no keys".into()));
            }
            let hash = rsa_hash(handle).await;
            let mut accepted = false;
            for identity in identities {
                let key = identity.public_key().into_owned();
                match handle
                    .authenticate_publickey_with(ssh.user.clone(), key, hash, &mut agent)
                    .await
                {
                    Ok(result) if result.success() => {
                        accepted = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(e) => tracing::debug!("SSH agent key not usable: {e:?}"),
                }
            }
            accepted
        }
    };
    if accepted {
        Ok(())
    } else {
        Err(Error::Connect(format!(
            "SSH authentication failed for {} ({})",
            ssh.display_target(),
            ssh.auth
        )))
    }
}

async fn rsa_hash(handle: &Handle<HostKeyCheck>) -> Option<HashAlg> {
    handle
        .best_supported_rsa_hash()
        .await
        .ok()
        .flatten()
        .flatten()
}

#[derive(Default)]
struct HostKeyOutcome {
    /// Why the host key was rejected.
    rejected: Option<String>,
    /// Fingerprint of a host key seen for the first time.
    learned: Option<String>,
}

struct HostKeyCheck {
    host: String,
    port: u16,
    known_hosts: Option<PathBuf>,
    use_user_known_hosts: bool,
    trust_new_hosts: bool,
    outcome: Arc<Mutex<HostKeyOutcome>>,
}

impl client::Handler for HostKeyCheck {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key, .. } = server_key else {
            self.reject("SSH host certificates are not supported yet".into());
            return Ok(false);
        };
        let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();

        let mut files = Vec::new();
        if self.use_user_known_hosts
            && let Some(home) = dirs::home_dir()
        {
            files.push(home.join(".ssh").join("known_hosts"));
        }
        files.extend(self.known_hosts.clone());
        for file in files.iter().filter(|f| f.exists()) {
            match russh::keys::check_known_hosts_path(&self.host, self.port, key, file) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(russh::keys::Error::KeyChanged { line }) => {
                    self.reject(format!(
                        "the SSH host key of {} has CHANGED (now {fingerprint}; see {}:{line}). \
                         This can mean someone is intercepting the connection. If the server \
                         was reinstalled, remove that line and connect again.",
                        self.host,
                        file.display()
                    ));
                    return Ok(false);
                }
                Err(e) => tracing::warn!("cannot read {}: {e}", file.display()),
            }
        }

        // Unknown host: trust on first use and remember it.
        if !self.trust_new_hosts {
            self.reject(format!(
                "unknown SSH host {} ({fingerprint}); trusting new hosts is turned off, \
                 add it to ~/.ssh/known_hosts first",
                self.host
            ));
            return Ok(false);
        }
        let Some(file) = &self.known_hosts else {
            self.reject(format!(
                "unknown SSH host {} ({fingerprint}); add it to ~/.ssh/known_hosts",
                self.host
            ));
            return Ok(false);
        };
        if let Err(e) =
            russh::keys::known_hosts::learn_known_hosts_path(&self.host, self.port, key, file)
        {
            tracing::warn!("cannot remember the host key in {}: {e}", file.display());
        }
        tracing::info!("new SSH host {} ({fingerprint})", self.host);
        self.outcome.lock().expect("lock").learned = Some(fingerprint);
        Ok(true)
    }
}

impl HostKeyCheck {
    fn reject(&self, reason: String) {
        self.outcome.lock().expect("lock").rejected = Some(reason);
    }
}

/// A connection that keeps its tunnel open for as long as it lives.
pub(crate) struct Tunneled {
    pub(crate) inner: Arc<dyn Connection>,
    pub(crate) _tunnel: Arc<Tunnel>,
}

#[async_trait]
impl Connection for Tunneled {
    fn kind(&self) -> DriverKind {
        self.inner.kind()
    }

    async fn server_version(&self) -> Result<String> {
        self.inner.server_version().await
    }

    async fn ping(&self) -> Result<()> {
        self.inner.ping().await
    }

    fn is_closed(&self) -> bool {
        self._tunnel.is_closed() || self.inner.is_closed()
    }

    async fn execute(&self, sql: &str, batch_size: usize) -> Result<QueryStream> {
        self.check_tunnel()?;
        let stream = self.inner.execute(sql, batch_size).await?;
        Ok(watch_tunnel(stream, self._tunnel.clone()))
    }

    async fn execute_with_params(
        &self,
        sql: &str,
        params: &[Value],
        batch_size: usize,
    ) -> Result<QueryStream> {
        self.check_tunnel()?;
        let stream = self
            .inner
            .execute_with_params(sql, params, batch_size)
            .await?;
        Ok(watch_tunnel(stream, self._tunnel.clone()))
    }

    fn cancel_handle(&self) -> Arc<dyn CancelHandle> {
        self.inner.cancel_handle()
    }

    async fn list_schemas(&self) -> Result<Vec<String>> {
        self.inner.list_schemas().await
    }

    async fn list_tables(&self, schema: &str) -> Result<Vec<TableInfo>> {
        self.inner.list_tables(schema).await
    }

    async fn list_columns(&self, schema: &str) -> Result<Vec<ColumnInfo>> {
        self.inner.list_columns(schema).await
    }

    async fn list_foreign_keys(&self, schema: &str) -> Result<Vec<tabula_core::ForeignKeyInfo>> {
        self.inner.list_foreign_keys(schema).await
    }

    async fn current_schema(&self) -> Result<Option<String>> {
        self.inner.current_schema().await
    }

    async fn list_databases(&self) -> Result<Vec<String>> {
        self.inner.list_databases().await
    }

    async fn current_database(&self) -> Result<Option<String>> {
        self.inner.current_database().await
    }

    fn begin_statement(&self) -> &'static str {
        self.inner.begin_statement()
    }

    fn quote_ident(&self, ident: &str) -> String {
        self.inner.quote_ident(ident)
    }
}

impl Tunneled {
    fn check_tunnel(&self) -> Result<()> {
        if self._tunnel.is_closed() {
            return Err(tunnel_lost(&self._tunnel));
        }
        Ok(())
    }
}

fn tunnel_lost(tunnel: &Tunnel) -> Error {
    Error::Connect(format!(
        "the SSH tunnel through {} closed; reconnect to continue",
        tunnel.ssh_target()
    ))
}

/// How often a running statement checks that its tunnel is still up.
const TUNNEL_CHECK: Duration = Duration::from_secs(2);

/// End `stream` with an error as soon as the tunnel closes, so a statement
/// waiting on a dead tunnel fails promptly instead of waiting forever.
///
/// The stream is polled by whoever reads the results (the UI executor, not
/// Tokio), so the periodic check runs as a task on the Tokio runtime the
/// statement was started from and reports through a runtime-agnostic
/// channel. Without a runtime the stream is passed through unwatched.
fn watch_tunnel(stream: QueryStream, tunnel: Arc<Tunnel>) -> QueryStream {
    use futures::StreamExt;
    use futures::channel::oneshot;
    use futures::future::{Either, select};

    let closed = tokio::runtime::Handle::try_current().ok().map(|handle| {
        let (tx, rx) = oneshot::channel::<()>();
        let watched = tunnel.clone();
        handle.spawn(async move {
            loop {
                // The stream was dropped: nobody is waiting any more.
                if tx.is_canceled() {
                    return;
                }
                if watched.is_closed() {
                    let _ = tx.send(());
                    return;
                }
                tokio::time::sleep(TUNNEL_CHECK).await;
            }
        });
        rx
    });

    futures::stream::unfold(Some((stream, tunnel, closed)), |state| async move {
        let (mut stream, tunnel, mut closed) = state?;
        let Some(rx) = closed.as_mut() else {
            let item = stream.next().await?;
            return Some((item, Some((stream, tunnel, None))));
        };
        match select(stream.next(), rx).await {
            Either::Left((Some(item), _)) => Some((item, Some((stream, tunnel, closed)))),
            Either::Left((None, _)) => None,
            Either::Right((Ok(()), _)) => Some((Err(tunnel_lost(&tunnel)), None)),
            // The watcher task is gone (runtime shutting down): keep reading.
            Either::Right((Err(_), _)) => {
                let item = stream.next().await?;
                Some((item, Some((stream, tunnel, None))))
            }
        }
    })
    .boxed()
}

/// Point `config` at the local end of `tunnel`.
pub(crate) fn through(config: &ConnectionConfig, tunnel: &Tunnel) -> ConnectionConfig {
    let mut config = config.clone();
    config.socket_override = Some(tunnel.local_addr());
    config
}
