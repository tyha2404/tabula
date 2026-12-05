use std::collections::BTreeMap;
use std::fmt;
use std::net::SocketAddr;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DriverKind {
    Postgres,
    MySql,
    Sqlite,
}

impl DriverKind {
    pub const ALL: [DriverKind; 3] = [DriverKind::Postgres, DriverKind::MySql, DriverKind::Sqlite];

    pub fn default_port(self) -> Option<u16> {
        match self {
            DriverKind::Postgres => Some(5432),
            DriverKind::MySql => Some(3306),
            DriverKind::Sqlite => None,
        }
    }

    /// Whether this backend talks to a server over the network.
    pub fn is_networked(self) -> bool {
        self != DriverKind::Sqlite
    }

    pub fn url_scheme(self) -> &'static str {
        match self {
            DriverKind::Postgres => "postgres",
            DriverKind::MySql => "mysql",
            DriverKind::Sqlite => "sqlite",
        }
    }

    fn from_scheme(scheme: &str) -> Option<Self> {
        match scheme {
            "postgres" | "postgresql" => Some(DriverKind::Postgres),
            "mysql" | "mariadb" => Some(DriverKind::MySql),
            "sqlite" => Some(DriverKind::Sqlite),
            _ => None,
        }
    }
}

impl fmt::Display for DriverKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            DriverKind::Postgres => "PostgreSQL",
            DriverKind::MySql => "MySQL / MariaDB",
            DriverKind::Sqlite => "SQLite",
        })
    }
}

/// TLS policy, modelled on libpq's `sslmode`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SslMode {
    /// Never use TLS.
    Disable,
    /// Use TLS when the server supports it, without verifying the certificate.
    #[default]
    Prefer,
    /// Require TLS, without verifying the certificate.
    Require,
    /// Require TLS and a certificate signed by a trusted CA (any host name).
    VerifyCa,
    /// Require TLS, a trusted certificate, and a matching host name.
    VerifyFull,
}

impl SslMode {
    pub const ALL: [SslMode; 5] = [
        SslMode::Disable,
        SslMode::Prefer,
        SslMode::Require,
        SslMode::VerifyCa,
        SslMode::VerifyFull,
    ];

    /// Parse libpq (`verify-full`) or MySQL (`VERIFY_IDENTITY`) spellings.
    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().replace('_', "-").as_str() {
            "disable" | "disabled" | "false" | "0" => Some(SslMode::Disable),
            "allow" | "prefer" | "preferred" => Some(SslMode::Prefer),
            "require" | "required" | "true" | "1" => Some(SslMode::Require),
            "verify-ca" => Some(SslMode::VerifyCa),
            "verify-full" | "verify-identity" => Some(SslMode::VerifyFull),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            SslMode::Disable => "disable",
            SslMode::Prefer => "prefer",
            SslMode::Require => "require",
            SslMode::VerifyCa => "verify-ca",
            SslMode::VerifyFull => "verify-full",
        }
    }

    pub fn verifies_certificate(self) -> bool {
        matches!(self, SslMode::VerifyCa | SslMode::VerifyFull)
    }
}

impl fmt::Display for SslMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Which kind of environment a connection points at. Shown as a color so a
/// production database is never mistaken for a local one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Environment {
    #[default]
    None,
    Development,
    Staging,
    Production,
}

impl Environment {
    pub const ALL: [Environment; 4] = [
        Environment::None,
        Environment::Development,
        Environment::Staging,
        Environment::Production,
    ];
}

impl fmt::Display for Environment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Environment::None => "None",
            Environment::Development => "Development",
            Environment::Staging => "Staging",
            Environment::Production => "Production",
        })
    }
}

/// How to authenticate to an SSH server.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SshAuth {
    /// Keys held by the running SSH agent (`SSH_AUTH_SOCK`).
    #[default]
    Agent,
    Password,
    /// A private key file, optionally protected by a passphrase.
    Key,
}

impl SshAuth {
    pub const ALL: [SshAuth; 3] = [SshAuth::Agent, SshAuth::Password, SshAuth::Key];
}

impl fmt::Display for SshAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SshAuth::Agent => "SSH agent",
            SshAuth::Password => "Password",
            SshAuth::Key => "Key file",
        })
    }
}

/// Reach the database through an SSH server (local port forwarding).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SshConfig {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub auth: SshAuth,
    /// Private key file, for [`SshAuth::Key`].
    pub key_path: Option<PathBuf>,
    /// The password, or the key passphrase. Never serialized; remembered in
    /// the keychain together with the database password.
    #[serde(skip)]
    pub secret: Option<String>,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            host: String::new(),
            port: 22,
            user: String::new(),
            auth: SshAuth::default(),
            key_path: None,
            secret: None,
        }
    }
}

impl SshConfig {
    /// `user@host:port`.
    pub fn display_target(&self) -> String {
        let mut s = format!("{}@{}", self.user, self.host);
        if self.port != 22 {
            s.push_str(&format!(":{}", self.port));
        }
        s
    }

    pub fn validate(&self) -> Result<()> {
        if self.host.trim().is_empty() {
            return Err(Error::Config("SSH host is required".into()));
        }
        if self.user.trim().is_empty() {
            return Err(Error::Config("SSH user is required".into()));
        }
        if self.auth == SshAuth::Key {
            match &self.key_path {
                None => return Err(Error::Config("SSH key file is required".into())),
                Some(p) if !p.exists() => {
                    return Err(Error::Config(format!(
                        "SSH key file not found: {}",
                        p.display()
                    )));
                }
                Some(_) => {}
            }
        }
        Ok(())
    }
}

impl fmt::Debug for SshConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SshConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("auth", &self.auth)
            .field("key_path", &self.key_path)
            .field("secret", &self.secret.as_ref().map(|_| "***"))
            .finish()
    }
}

/// `options` key: statement timeout in seconds.
pub const OPT_STATEMENT_TIMEOUT: &str = "statement_timeout";
/// `options` key: how long a statement waits for a lock, in seconds.
pub const OPT_LOCK_TIMEOUT: &str = "lock_timeout";
/// `options` key: how long a session may sit idle inside an open
/// transaction before the server ends it, in seconds (PostgreSQL).
pub const OPT_IDLE_IN_TRANSACTION_TIMEOUT: &str = "idle_in_transaction_timeout";

/// Effective server-side limits of a session (`None` = no limit).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionTimeouts {
    pub statement_secs: Option<u32>,
    pub lock_secs: Option<u32>,
    pub idle_in_transaction_secs: Option<u32>,
}

/// Everything needed to open a connection, plus how to present it.
///
/// The password is never serialized: it lives in memory, and the connection
/// manager persists it in the OS keychain when `remember_password` is set.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub kind: DriverKind,
    pub host: String,
    pub port: Option<u16>,
    pub user: Option<String>,
    #[serde(skip)]
    pub password: Option<String>,
    pub remember_password: bool,
    /// Database name, or the file path for SQLite.
    pub database: Option<String>,
    pub ssl_mode: SslMode,
    /// PEM file with the CA certificate(s) to trust instead of the system roots.
    pub ssl_root_cert: Option<PathBuf>,
    pub environment: Environment,
    /// Folder shown in the connection list.
    pub group: Option<String>,
    /// Open sessions in read-only mode where the database supports it.
    pub read_only: bool,
    /// Extra driver options (e.g. `application_name`, `connect_timeout`).
    pub options: BTreeMap<String, String>,
    /// Show every database of the server in the explorer, not only
    /// `database` (PostgreSQL, where each database needs its own session).
    pub show_all_databases: bool,
    /// Connect through an SSH tunnel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ssh: Option<SshConfig>,
    /// Connect to this socket instead of `host:port`, still using `host` for
    /// TLS verification. Set at runtime when going through a tunnel.
    #[serde(skip)]
    pub socket_override: Option<SocketAddr>,
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self::new(DriverKind::Postgres)
    }
}

impl ConnectionConfig {
    pub fn new(kind: DriverKind) -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            kind,
            host: if kind.is_networked() {
                "localhost".into()
            } else {
                String::new()
            },
            port: None,
            user: None,
            password: None,
            remember_password: false,
            database: None,
            ssl_mode: SslMode::default(),
            ssl_root_cert: None,
            environment: Environment::None,
            group: None,
            read_only: false,
            options: BTreeMap::new(),
            show_all_databases: true,
            ssh: None,
            socket_override: None,
        }
    }

    /// Parse a connection URL such as `postgres://user:pass@host:5432/db?sslmode=disable`.
    pub fn from_url(input: &str) -> Result<Self> {
        let url = Url::parse(input.trim()).map_err(|e| Error::Config(format!("bad URL: {e}")))?;
        let kind = DriverKind::from_scheme(url.scheme())
            .ok_or_else(|| Error::Config(format!("unknown database type `{}`", url.scheme())))?;

        let decode = |s: &str| {
            url::form_urlencoded::parse(format!("x={s}").as_bytes())
                .next()
                .map(|(_, v)| v.into_owned())
                .unwrap_or_default()
        };
        let non_empty = |s: String| (!s.is_empty()).then_some(s);

        let mut config = Self::new(kind);
        if kind == DriverKind::Sqlite {
            // sqlite:///abs/path.db  or  sqlite://relative.db
            let path = format!("{}{}", url.host_str().unwrap_or(""), url.path());
            config.database = non_empty(decode(&path));
        } else {
            config.host = url
                .host_str()
                .ok_or_else(|| Error::Config("missing host".into()))?
                .trim_start_matches('[')
                .trim_end_matches(']')
                .to_string();
            config.database = non_empty(decode(url.path().trim_start_matches('/')));
        }
        config.port = url.port();
        config.user = non_empty(decode(url.username()));
        config.password = url.password().map(decode);

        for (key, value) in url.query_pairs() {
            match key.as_ref() {
                "sslmode" | "ssl-mode" | "ssl_mode" => {
                    config.ssl_mode = SslMode::parse(&value)
                        .ok_or_else(|| Error::Config(format!("unknown sslmode `{value}`")))?;
                }
                "sslrootcert" | "ssl-ca" => {
                    config.ssl_root_cert = Some(PathBuf::from(value.as_ref()))
                }
                _ => {
                    config.options.insert(key.into_owned(), value.into_owned());
                }
            }
        }
        Ok(config)
    }

    /// Build a URL for this connection. The password is never included.
    pub fn to_url(&self) -> String {
        let scheme = self.kind.url_scheme();
        if self.kind == DriverKind::Sqlite {
            return format!("{scheme}://{}", self.database.as_deref().unwrap_or(""));
        }
        let mut url = Url::parse(&format!("{scheme}://placeholder")).expect("static URL");
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let _ = url.set_host(Some(&host));
        let _ = url.set_port(self.port);
        if let Some(user) = &self.user {
            let _ = url.set_username(user);
        }
        url.set_path(self.database.as_deref().unwrap_or(""));
        {
            let mut q = url.query_pairs_mut();
            if self.ssl_mode != SslMode::default() {
                q.append_pair("sslmode", self.ssl_mode.as_str());
            }
            if let Some(cert) = &self.ssl_root_cert {
                q.append_pair("sslrootcert", &cert.to_string_lossy());
            }
            for (k, v) in &self.options {
                q.append_pair(k, v);
            }
        }
        let s = url.to_string();
        s.strip_suffix('?').map(str::to_owned).unwrap_or(s)
    }

    pub fn port_or_default(&self) -> Option<u16> {
        self.port.or(self.kind.default_port())
    }

    pub fn option(&self, key: &str) -> Option<&str> {
        self.options.get(key).map(String::as_str)
    }

    /// Name to show in lists: the user-given name, or the target.
    pub fn display_name(&self) -> String {
        if self.name.trim().is_empty() {
            self.display_target()
        } else {
            self.name.clone()
        }
    }

    /// Stable key for "the same connection" across sessions: the saved id,
    /// or for an unsaved one (a URL) its scheme and target. Never includes
    /// the password.
    pub fn identity(&self) -> String {
        if !self.id.is_empty() {
            return self.id.clone();
        }
        format!("{}://{}", self.kind.url_scheme(), self.display_target())
    }

    /// Short label such as `postgres@localhost:5432/app`.
    pub fn display_target(&self) -> String {
        if self.kind == DriverKind::Sqlite {
            return self.database.clone().unwrap_or_default();
        }
        let mut s = String::new();
        if let Some(user) = &self.user {
            s.push_str(user);
            s.push('@');
        }
        s.push_str(&self.host);
        if let Some(port) = self.port_or_default() {
            s.push_str(&format!(":{port}"));
        }
        if let Some(db) = &self.database {
            s.push('/');
            s.push_str(db);
        }
        s
    }

    /// Server-side limits for every session of this connection, read from
    /// `options` (`statement_timeout`, `lock_timeout`,
    /// `idle_in_transaction_timeout`, in seconds; `0` turns one off).
    ///
    /// Production connections get a lock timeout and an idle-in-transaction
    /// timeout by default, so a statement from the editor cannot queue
    /// behind a lock (and pile the application's queries up behind it), and
    /// a forgotten open transaction cannot hold locks for hours. There is no
    /// default statement timeout: it would also cut long exports.
    pub fn session_timeouts(&self) -> SessionTimeouts {
        let production = self.environment == Environment::Production;
        let read = |key: &str, default: Option<u32>| match self.option(key) {
            Some(v) => v.trim().parse::<u32>().ok().filter(|&n| n > 0),
            None => default,
        };
        SessionTimeouts {
            statement_secs: read(OPT_STATEMENT_TIMEOUT, None),
            lock_secs: read(OPT_LOCK_TIMEOUT, production.then_some(10)),
            idle_in_transaction_secs: read(
                OPT_IDLE_IN_TRANSACTION_TIMEOUT,
                production.then_some(15 * 60),
            ),
        }
    }

    /// Check the fields a driver needs before trying to connect.
    pub fn validate(&self) -> Result<()> {
        if self.kind.is_networked() && self.host.trim().is_empty() {
            return Err(Error::Config("host is required".into()));
        }
        if self.kind == DriverKind::Sqlite
            && self.database.as_deref().unwrap_or("").trim().is_empty()
        {
            return Err(Error::Config("database file is required".into()));
        }
        if let Some(cert) = &self.ssl_root_cert
            && self.ssl_mode.verifies_certificate()
            && !cert.exists()
        {
            return Err(Error::Config(format!(
                "CA file not found: {}",
                cert.display()
            )));
        }
        if let Some(ssh) = &self.ssh {
            if !self.kind.is_networked() {
                return Err(Error::Config(format!(
                    "{} does not use the network, so it cannot use an SSH tunnel",
                    self.kind
                )));
            }
            ssh.validate()?;
        }
        Ok(())
    }
}

// Hand-written so the password never ends up in logs.
impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("kind", &self.kind)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("user", &self.user)
            .field("password", &self.password.as_ref().map(|_| "***"))
            .field("database", &self.database)
            .field("ssl_mode", &self.ssl_mode)
            .field("environment", &self.environment)
            .field("read_only", &self.read_only)
            .field("options", &self.options)
            .field("ssh", &self.ssh)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn identity_is_the_id_or_the_target_without_password() {
        let mut c = ConnectionConfig::new(DriverKind::Postgres);
        c.host = "db.local".into();
        c.user = Some("app".into());
        c.password = Some("secret".into());
        c.database = Some("shop".into());
        assert_eq!(c.identity(), "postgres://app@db.local:5432/shop");
        assert!(!c.identity().contains("secret"));
        c.id = "abc".into();
        assert_eq!(c.identity(), "abc");
    }

    use super::*;

    #[test]
    fn session_timeouts_default_on_production_only() {
        let mut c = ConnectionConfig::new(DriverKind::Postgres);
        assert_eq!(c.session_timeouts(), SessionTimeouts::default());
        c.environment = Environment::Production;
        let t = c.session_timeouts();
        assert_eq!(t.lock_secs, Some(10));
        assert_eq!(t.idle_in_transaction_secs, Some(900));
        assert_eq!(t.statement_secs, None);
        c.options.insert(OPT_LOCK_TIMEOUT.into(), "0".into());
        c.options.insert(OPT_STATEMENT_TIMEOUT.into(), "60".into());
        let t = c.session_timeouts();
        assert_eq!(t.lock_secs, None, "0 turns the default off");
        assert_eq!(t.statement_secs, Some(60));
    }

    #[test]
    fn parses_postgres_url() {
        let c = ConnectionConfig::from_url(
            "postgresql://alice:p%40ss@db.local:6543/sales?sslmode=verify-full&application_name=x",
        )
        .unwrap();
        assert_eq!(c.kind, DriverKind::Postgres);
        assert_eq!(c.host, "db.local");
        assert_eq!(c.port, Some(6543));
        assert_eq!(c.user.as_deref(), Some("alice"));
        assert_eq!(c.password.as_deref(), Some("p@ss"));
        assert_eq!(c.database.as_deref(), Some("sales"));
        assert_eq!(c.ssl_mode, SslMode::VerifyFull);
        assert_eq!(c.option("application_name"), Some("x"));
        assert_eq!(c.option("sslmode"), None);
        assert_eq!(c.display_target(), "alice@db.local:6543/sales");
    }

    #[test]
    fn parses_mysql_ssl_spelling() {
        let c = ConnectionConfig::from_url("mysql://root@h/app?ssl-mode=VERIFY_IDENTITY").unwrap();
        assert_eq!(c.kind, DriverKind::MySql);
        assert_eq!(c.ssl_mode, SslMode::VerifyFull);
    }

    #[test]
    fn default_port_and_no_database() {
        let c = ConnectionConfig::from_url("postgres://localhost").unwrap();
        assert_eq!(c.port, None);
        assert_eq!(c.port_or_default(), Some(5432));
        assert_eq!(c.database, None);
        assert_eq!(c.user, None);
        assert_eq!(c.ssl_mode, SslMode::Prefer);
    }

    #[test]
    fn parses_sqlite_path() {
        let c = ConnectionConfig::from_url("sqlite:///tmp/app.db").unwrap();
        assert_eq!(c.kind, DriverKind::Sqlite);
        assert_eq!(c.database.as_deref(), Some("/tmp/app.db"));
        assert_eq!(c.to_url(), "sqlite:///tmp/app.db");
    }

    #[test]
    fn url_round_trip_omits_password() {
        let url = "postgres://bob:secret@db:5433/app?sslmode=require&connect_timeout=5";
        let c = ConnectionConfig::from_url(url).unwrap();
        let back = c.to_url();
        assert!(!back.contains("secret"), "{back}");
        let again = ConnectionConfig::from_url(&back).unwrap();
        assert_eq!(again.host, "db");
        assert_eq!(again.port, Some(5433));
        assert_eq!(again.ssl_mode, SslMode::Require);
        assert_eq!(again.option("connect_timeout"), Some("5"));
    }

    #[test]
    fn rejects_unknown_scheme_and_sslmode() {
        assert!(matches!(
            ConnectionConfig::from_url("oracle://x"),
            Err(Error::Config(_))
        ));
        assert!(matches!(
            ConnectionConfig::from_url("postgres://h?sslmode=maybe"),
            Err(Error::Config(_))
        ));
    }

    #[test]
    fn validate_requires_host_or_file() {
        let mut c = ConnectionConfig::new(DriverKind::Postgres);
        c.host.clear();
        assert!(c.validate().is_err());
        let c = ConnectionConfig::new(DriverKind::Sqlite);
        assert!(c.validate().is_err());
    }

    #[test]
    fn debug_hides_password() {
        let c = ConnectionConfig::from_url("postgres://u:secret@h/db").unwrap();
        assert!(!format!("{c:?}").contains("secret"));
    }

    #[test]
    fn ssh_settings_round_trip_without_secret() {
        let mut c = ConnectionConfig::from_url("postgres://u@db.internal/app").unwrap();
        c.ssh = Some(SshConfig {
            host: "bastion".into(),
            user: "deploy".into(),
            auth: SshAuth::Password,
            secret: Some("hunter2".into()),
            ..SshConfig::default()
        });
        c.validate().unwrap();
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("hunter2"), "{json}");
        assert!(!format!("{c:?}").contains("hunter2"));
        let back: ConnectionConfig = serde_json::from_str(&json).unwrap();
        let ssh = back.ssh.unwrap();
        assert_eq!((ssh.host.as_str(), ssh.port), ("bastion", 22));
        assert_eq!(ssh.display_target(), "deploy@bastion");

        c.ssh.as_mut().unwrap().user.clear();
        assert!(c.validate().is_err());
        let mut lite = ConnectionConfig::new(DriverKind::Sqlite);
        lite.database = Some("x.db".into());
        lite.ssh = Some(SshConfig::default());
        assert!(lite.validate().is_err());
    }

    #[test]
    fn password_is_not_serialized() {
        let c = ConnectionConfig::from_url("postgres://u:secret@h/db").unwrap();
        let json = serde_json::to_string(&c).unwrap();
        assert!(!json.contains("secret"), "{json}");
    }
}
