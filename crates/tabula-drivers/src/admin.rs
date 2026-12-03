//! S15 — Server Administration: process monitor, kill query/connection,
//! server metrics, and backup/restore command builders.

use tabula_core::DriverKind;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupCommand {
    pub program: &'static str,
    pub args: Vec<String>,
}

pub fn list_processes_sql(kind: DriverKind) -> &'static str {
    match kind {
        DriverKind::Postgres => {
            "SELECT pid::text AS id, usename AS \"user\", COALESCE(client_addr::text, 'local') AS host, \
             datname AS db, COALESCE(state, '') AS state, \
             COALESCE(EXTRACT(EPOCH FROM (now() - query_start))::bigint, 0) AS time_sec, \
             COALESCE(query, '') AS info \
             FROM pg_stat_activity WHERE pid <> pg_backend_pid() ORDER BY query_start NULLS LAST"
        }
        DriverKind::MySql => "SHOW FULL PROCESSLIST",
        DriverKind::Sqlite => "PRAGMA database_list",
    }
}

pub fn kill_query_sql(kind: DriverKind, process_id: &str) -> Option<String> {
    match kind {
        DriverKind::Postgres => Some(format!("SELECT pg_cancel_backend({process_id})")),
        DriverKind::MySql => Some(format!("KILL QUERY {process_id}")),
        DriverKind::Sqlite => None,
    }
}

pub fn kill_connection_sql(kind: DriverKind, process_id: &str) -> Option<String> {
    match kind {
        DriverKind::Postgres => Some(format!("SELECT pg_terminate_backend({process_id})")),
        DriverKind::MySql => Some(format!("KILL {process_id}")),
        DriverKind::Sqlite => None,
    }
}

pub fn build_backup_command(
    kind: DriverKind,
    database: &str,
    output_path: &str,
) -> BackupCommand {
    match kind {
        DriverKind::Postgres => BackupCommand {
            program: "pg_dump",
            args: vec![
                "--format=custom".to_string(),
                format!("--file={output_path}"),
                database.to_string(),
            ],
        },
        DriverKind::MySql => BackupCommand {
            program: "mysqldump",
            args: vec![
                "--single-transaction".to_string(),
                format!("--result-file={output_path}"),
                database.to_string(),
            ],
        },
        DriverKind::Sqlite => BackupCommand {
            program: "sqlite3",
            args: vec![database.to_string(), format!(".backup '{output_path}'")],
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_admin_sql_and_backup_commands() {
        assert!(list_processes_sql(DriverKind::Postgres).contains("pg_stat_activity"));
        assert_eq!(
            kill_query_sql(DriverKind::Postgres, "123").as_deref(),
            Some("SELECT pg_cancel_backend(123)")
        );
        assert_eq!(
            kill_connection_sql(DriverKind::MySql, "45").as_deref(),
            Some("KILL 45")
        );
        let cmd = build_backup_command(DriverKind::Postgres, "mydb", "/tmp/mydb.dump");
        assert_eq!(cmd.program, "pg_dump");
    }
}
