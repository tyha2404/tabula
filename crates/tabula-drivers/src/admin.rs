//! S15 — Server Administration: process monitor, kill query/connection,
//! server metrics, and backup/restore command builders.
//!
//! Nothing here builds SQL or shell text from untrusted strings:
//!
//! * kill statements take a numeric process id ([`parse_process_id`] turns the
//!   `id` column of [`list_processes_sql`] into one, rejecting anything that is
//!   not plain digits);
//! * backup commands are a program plus an argument vector plus environment
//!   variables ([`BackupCommand`]), meant for `std::process::Command` — never
//!   for a shell. Passwords go in the environment (`PGPASSWORD`, `MYSQL_PWD`),
//!   never on the command line where other users could see them in `ps`.

use tabula_core::{ConnectionConfig, DriverKind, Error, Result};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessInfo {
    pub id: String,
    pub user: String,
    pub host: String,
    pub db: Option<String>,
    pub state: String,
    pub time_sec: u64,
    pub info: String,
}

impl ProcessInfo {
    /// The process id as a number, for [`kill_query_sql`] / [`kill_connection_sql`].
    pub fn numeric_id(&self) -> Result<u64> {
        parse_process_id(&self.id)
    }
}

/// An external program invocation: run it with
/// `Command::new(program).args(&args).envs(env.iter().cloned())`, never
/// through a shell.
#[derive(Clone, PartialEq, Eq)]
pub struct BackupCommand {
    pub program: &'static str,
    pub args: Vec<String>,
    /// Extra environment variables (credentials live here, not in `args`).
    pub env: Vec<(String, String)>,
}

impl std::fmt::Debug for BackupCommand {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print passwords in logs.
        let env: Vec<(&str, &str)> = self
            .env
            .iter()
            .map(|(k, v)| {
                let hidden = k.contains("PWD") || k.contains("PASSWORD");
                (k.as_str(), if hidden { "***" } else { v.as_str() })
            })
            .collect();
        f.debug_struct("BackupCommand")
            .field("program", &self.program)
            .field("args", &self.args)
            .field("env", &env)
            .finish()
    }
}

pub fn list_processes_sql(kind: DriverKind) -> &'static str {
    match kind {
        DriverKind::Postgres => {
            "SELECT pid::text AS id, usename AS \"user\", COALESCE(client_addr::text, 'local') AS host, \
             datname AS db, COALESCE(state, '') AS state, \
             COALESCE(EXTRACT(EPOCH FROM (now() - query_start))::bigint, 0) AS time_sec, \
             COALESCE(query, '') AS info \
             FROM pg_stat_activity WHERE pid <> pg_backend_pid() AND backend_type = 'client backend' \
             ORDER BY query_start NULLS LAST"
        }
        DriverKind::MySql => "SHOW FULL PROCESSLIST",
        DriverKind::Sqlite => "PRAGMA database_list",
    }
}

/// Parse a process id shown by [`list_processes_sql`]: ASCII digits only
/// (surrounding whitespace allowed), so it can never smuggle SQL into a kill
/// statement.
pub fn parse_process_id(id: &str) -> Result<u64> {
    let id = id.trim();
    if id.is_empty() || !id.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::Config(format!("invalid process id: {id:?}")));
    }
    id.parse()
        .map_err(|_| Error::Config(format!("invalid process id: {id:?}")))
}

/// Statement cancelling the query currently run by `process_id`.
pub fn kill_query_sql(kind: DriverKind, process_id: u64) -> Option<String> {
    match kind {
        DriverKind::Postgres => Some(format!("SELECT pg_cancel_backend({process_id})")),
        DriverKind::MySql => Some(format!("KILL QUERY {process_id}")),
        DriverKind::Sqlite => None,
    }
}

/// Statement terminating the session `process_id`.
pub fn kill_connection_sql(kind: DriverKind, process_id: u64) -> Option<String> {
    match kind {
        DriverKind::Postgres => Some(format!("SELECT pg_terminate_backend({process_id})")),
        DriverKind::MySql => Some(format!("KILL {process_id}")),
        DriverKind::Sqlite => None,
    }
}

/// Build the command that backs up the database of `config` into
/// `output_path`:
///
/// * PostgreSQL: `pg_dump --format=custom --file=OUT --host=H --port=P
///   --username=U --no-password --dbname=dbname='DB'` with `PGPASSWORD` (and
///   `PGSSLMODE`) in the environment. The database name is passed as a quoted
///   conninfo value, so a name such as `host=evil` is just a name.
/// * MySQL: `mysqldump --single-transaction --no-tablespaces --result-file=OUT --host=H
///   --port=P --user=U --protocol=TCP -- DB` with `MYSQL_PWD` in the
///   environment; `--` ends option parsing so a name like `--foo` is a name.
/// * SQLite: `sqlite3 DB_PATH '.backup "OUT"'` with the output path
///   double-quoted and backslash-escaped for the sqlite3 shell; a database
///   path starting with `-` gets a `./` prefix so it is not read as an option.
///
/// Through an SSH tunnel (`socket_override`), host and port point at the
/// local end of the tunnel.
pub fn build_backup_command(config: &ConnectionConfig, output_path: &str) -> Result<BackupCommand> {
    let database = config
        .database
        .as_deref()
        .filter(|d| !d.is_empty())
        .ok_or_else(|| Error::Config("no database to back up".into()))?;
    if output_path.is_empty() {
        return Err(Error::Config("no output file given".into()));
    }
    reject_control_chars("database name", database)?;
    reject_control_chars("output path", output_path)?;

    let (host, port) = match config.socket_override {
        Some(addr) => (Some(addr.ip().to_string()), Some(addr.port())),
        None => (
            Some(config.host.clone()).filter(|h| !h.is_empty()),
            config.port_or_default(),
        ),
    };
    let user = config.user.clone().filter(|u| !u.is_empty());
    let password = config.password.clone().filter(|p| !p.is_empty());

    match config.kind {
        DriverKind::Postgres => {
            let mut args = vec![
                "--format=custom".to_string(),
                format!("--file={output_path}"),
            ];
            if let Some(host) = host {
                args.push(format!("--host={host}"));
            }
            if let Some(port) = port {
                args.push(format!("--port={port}"));
            }
            if let Some(user) = user {
                args.push(format!("--username={user}"));
            }
            // Fail instead of waiting for a password prompt nobody can answer.
            args.push("--no-password".to_string());
            args.push(format!("--dbname=dbname={}", conninfo_quote(database)));
            let mut env = Vec::new();
            if let Some(password) = password {
                env.push(("PGPASSWORD".to_string(), password));
            }
            env.push((
                "PGSSLMODE".to_string(),
                config.ssl_mode.as_str().to_string(),
            ));
            Ok(BackupCommand {
                program: "pg_dump",
                args,
                env,
            })
        }
        DriverKind::MySql => {
            let mut args = vec![
                "--single-transaction".to_string(),
                // Tablespace info needs the PROCESS privilege most users lack.
                "--no-tablespaces".to_string(),
                format!("--result-file={output_path}"),
            ];
            if let Some(host) = host {
                args.push(format!("--host={host}"));
            }
            if let Some(port) = port {
                args.push(format!("--port={port}"));
            }
            if let Some(user) = user {
                args.push(format!("--user={user}"));
            }
            args.push("--protocol=TCP".to_string());
            args.push("--".to_string());
            args.push(database.to_string());
            let env = password
                .map(|p| vec![("MYSQL_PWD".to_string(), p)])
                .unwrap_or_default();
            Ok(BackupCommand {
                program: "mysqldump",
                args,
                env,
            })
        }
        DriverKind::Sqlite => {
            let db_arg = if database.starts_with('-') {
                format!("./{database}")
            } else {
                database.to_string()
            };
            Ok(BackupCommand {
                program: "sqlite3",
                args: vec![
                    db_arg,
                    format!(".backup {}", sqlite_shell_quote(output_path)),
                ],
                env: Vec::new(),
            })
        }
    }
}

fn reject_control_chars(what: &str, value: &str) -> Result<()> {
    if value.chars().any(char::is_control) {
        return Err(Error::Config(format!(
            "{what} contains control characters: {value:?}"
        )));
    }
    Ok(())
}

/// A libpq conninfo value: single quotes, with `\` and `'` backslash-escaped.
fn conninfo_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}

/// An argument of a sqlite3 shell dot-command: inside double quotes the
/// shell resolves C-style backslash escapes, so escape `\` and `"`.
fn sqlite_shell_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(url: &str) -> ConnectionConfig {
        ConnectionConfig::from_url(url).unwrap()
    }

    fn sqlite(path: &str) -> ConnectionConfig {
        let mut c = ConnectionConfig::new(DriverKind::Sqlite);
        c.database = Some(path.into());
        c
    }

    #[test]
    fn generates_admin_sql_and_backup_commands() {
        assert!(list_processes_sql(DriverKind::Postgres).contains("pg_stat_activity"));
        assert_eq!(
            kill_query_sql(DriverKind::Postgres, 123).as_deref(),
            Some("SELECT pg_cancel_backend(123)")
        );
        assert_eq!(
            kill_connection_sql(DriverKind::MySql, 45).as_deref(),
            Some("KILL 45")
        );
        assert_eq!(kill_query_sql(DriverKind::Sqlite, 1), None);
        let cmd =
            build_backup_command(&config("postgres://localhost/mydb"), "/tmp/mydb.dump").unwrap();
        assert_eq!(cmd.program, "pg_dump");
    }

    #[test]
    fn process_ids_must_be_digits() {
        assert_eq!(parse_process_id(" 42 ").unwrap(), 42);
        for bad in [
            "1); DROP TABLE users; --",
            "1; DROP TABLE users",
            "",
            "-1",
            "1 2",
            "0x10",
            "99999999999999999999999",
        ] {
            assert!(parse_process_id(bad).is_err(), "{bad:?} accepted");
        }
        let p = ProcessInfo {
            id: "1); DROP TABLE users; --".into(),
            user: String::new(),
            host: String::new(),
            db: None,
            state: String::new(),
            time_sec: 0,
            info: String::new(),
        };
        assert!(p.numeric_id().is_err());
    }

    #[test]
    fn postgres_backup_passes_connection_and_hides_password() {
        let mut c = config("postgres://app:s3cret@db.example:5433/x");
        c.database = Some("host=evil.example user=x".into());
        let cmd = build_backup_command(&c, "/tmp/o").unwrap();
        assert_eq!(
            cmd.args,
            [
                "--format=custom",
                "--file=/tmp/o",
                "--host=db.example",
                "--port=5433",
                "--username=app",
                "--no-password",
                "--dbname=dbname='host=evil.example user=x'",
            ]
        );
        assert!(cmd.args.iter().all(|a| !a.contains("s3cret")));
        assert!(cmd.env.contains(&("PGPASSWORD".into(), "s3cret".into())));
        assert!(!format!("{cmd:?}").contains("s3cret"));
    }

    #[test]
    fn database_names_are_never_options() {
        let mut c = config("postgres://localhost/x");
        c.database = Some("--file=/etc/x".into());
        let cmd = build_backup_command(&c, "/tmp/o").unwrap();
        assert_eq!(cmd.args.last().unwrap(), "--dbname=dbname='--file=/etc/x'");
        c.database = Some("it's a \\ name".into());
        let cmd = build_backup_command(&c, "/tmp/o").unwrap();
        assert_eq!(
            cmd.args.last().unwrap(),
            "--dbname=dbname='it\\'s a \\\\ name'"
        );

        let mut m = config("mysql://root:pw@127.0.0.1:3307/x");
        m.database = Some("--foo".into());
        let cmd = build_backup_command(&m, "/tmp/o").unwrap();
        assert_eq!(cmd.program, "mysqldump");
        assert_eq!(
            cmd.args,
            [
                "--single-transaction",
                "--no-tablespaces",
                "--result-file=/tmp/o",
                "--host=127.0.0.1",
                "--port=3307",
                "--user=root",
                "--protocol=TCP",
                "--",
                "--foo",
            ]
        );
        assert_eq!(cmd.env, [("MYSQL_PWD".to_string(), "pw".to_string())]);

        let cmd = build_backup_command(&sqlite("-v.db"), "/tmp/o").unwrap();
        assert_eq!(cmd.args[0], "./-v.db");
    }

    #[test]
    fn sqlite_backup_path_is_quoted() {
        let cmd = build_backup_command(&sqlite("/tmp/a.db"), "/tmp/o' \".x\\y").unwrap();
        assert_eq!(cmd.program, "sqlite3");
        assert_eq!(cmd.args, ["/tmp/a.db", ".backup \"/tmp/o' \\\".x\\\\y\""]);
        // A newline would start a second dot-command (`.shell ...`).
        assert!(build_backup_command(&sqlite("/tmp/a.db"), "/tmp/o' \n.shell id").is_err());
        assert!(build_backup_command(&sqlite(""), "/tmp/o").is_err());
    }

    #[test]
    fn tunnel_uses_local_socket() {
        let mut c = config("postgres://u@db.internal:5432/app");
        c.socket_override = Some("127.0.0.1:40001".parse().unwrap());
        let cmd = build_backup_command(&c, "/tmp/o").unwrap();
        assert!(cmd.args.contains(&"--host=127.0.0.1".to_string()));
        assert!(cmd.args.contains(&"--port=40001".to_string()));
    }
}
