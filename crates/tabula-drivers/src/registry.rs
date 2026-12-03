//! S16 — Extended database driver registry & capability metadata.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExtendedDriverKind {
    Postgres,
    MySql,
    Sqlite,
    DuckDb,
    ClickHouse,
    SqlServer,
    Redis,
    MongoDb,
    Oracle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverDescriptor {
    pub kind: ExtendedDriverKind,
    pub display_name: &'static str,
    pub scheme: &'static str,
    pub default_port: Option<u16>,
    pub supports_sql: bool,
    pub supports_transactions: bool,
}

pub fn all_drivers() -> &'static [DriverDescriptor] {
    &[
        DriverDescriptor {
            kind: ExtendedDriverKind::Postgres,
            display_name: "PostgreSQL",
            scheme: "postgres",
            default_port: Some(5432),
            supports_sql: true,
            supports_transactions: true,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::MySql,
            display_name: "MySQL / MariaDB",
            scheme: "mysql",
            default_port: Some(3306),
            supports_sql: true,
            supports_transactions: true,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::Sqlite,
            display_name: "SQLite",
            scheme: "sqlite",
            default_port: None,
            supports_sql: true,
            supports_transactions: true,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::DuckDb,
            display_name: "DuckDB",
            scheme: "duckdb",
            default_port: None,
            supports_sql: true,
            supports_transactions: true,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::ClickHouse,
            display_name: "ClickHouse",
            scheme: "clickhouse",
            default_port: Some(8123),
            supports_sql: true,
            supports_transactions: false,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::SqlServer,
            display_name: "SQL Server",
            scheme: "mssql",
            default_port: Some(1433),
            supports_sql: true,
            supports_transactions: true,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::Redis,
            display_name: "Redis",
            scheme: "redis",
            default_port: Some(6379),
            supports_sql: false,
            supports_transactions: false,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::MongoDb,
            display_name: "MongoDB",
            scheme: "mongodb",
            default_port: Some(27017),
            supports_sql: false,
            supports_transactions: true,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::Oracle,
            display_name: "Oracle",
            scheme: "oracle",
            default_port: Some(1521),
            supports_sql: true,
            supports_transactions: true,
        },
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_all_9_driver_families() {
        let list = all_drivers();
        assert_eq!(list.len(), 9);
        assert!(list.iter().any(|d| d.kind == ExtendedDriverKind::DuckDb));
        assert!(list.iter().any(|d| d.kind == ExtendedDriverKind::ClickHouse));
        assert!(list.iter().any(|d| d.kind == ExtendedDriverKind::Redis && !d.supports_sql));
    }
}
