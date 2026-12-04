//! S16 — Extended database driver registry & capability metadata.
//!
//! The list names every database family Tabula may support one day, but only
//! entries with [`DriverDescriptor::available`] set have a working driver in
//! this build ([`crate::driver_for`] returns one). The UI must only offer
//! available drivers; the others are roadmap entries.

use tabula_core::DriverKind;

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

impl ExtendedDriverKind {
    /// The implemented driver kind, if this family has one.
    pub fn driver_kind(self) -> Option<DriverKind> {
        match self {
            ExtendedDriverKind::Postgres => Some(DriverKind::Postgres),
            ExtendedDriverKind::MySql => Some(DriverKind::MySql),
            ExtendedDriverKind::Sqlite => Some(DriverKind::Sqlite),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverDescriptor {
    pub kind: ExtendedDriverKind,
    pub display_name: &'static str,
    pub scheme: &'static str,
    pub default_port: Option<u16>,
    pub supports_sql: bool,
    pub supports_transactions: bool,
    /// A driver is implemented and compiled into this build. `false` means
    /// the entry is only planned: never offer it as a working choice.
    pub available: bool,
}

/// Drivers that actually work in this build.
pub fn available_drivers() -> impl Iterator<Item = &'static DriverDescriptor> {
    all_drivers().iter().filter(|d| d.available)
}

/// Every known database family, available or not (see
/// [`DriverDescriptor::available`]).
pub fn all_drivers() -> &'static [DriverDescriptor] {
    &[
        DriverDescriptor {
            kind: ExtendedDriverKind::Postgres,
            display_name: "PostgreSQL",
            scheme: "postgres",
            default_port: Some(5432),
            supports_sql: true,
            supports_transactions: true,
            available: cfg!(feature = "postgres"),
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::MySql,
            display_name: "MySQL / MariaDB",
            scheme: "mysql",
            default_port: Some(3306),
            supports_sql: true,
            supports_transactions: true,
            available: cfg!(feature = "mysql"),
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::Sqlite,
            display_name: "SQLite",
            scheme: "sqlite",
            default_port: None,
            supports_sql: true,
            supports_transactions: true,
            available: cfg!(feature = "sqlite"),
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::DuckDb,
            display_name: "DuckDB",
            scheme: "duckdb",
            default_port: None,
            supports_sql: true,
            supports_transactions: true,
            available: false,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::ClickHouse,
            display_name: "ClickHouse",
            scheme: "clickhouse",
            default_port: Some(8123),
            supports_sql: true,
            supports_transactions: false,
            available: false,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::SqlServer,
            display_name: "SQL Server",
            scheme: "mssql",
            default_port: Some(1433),
            supports_sql: true,
            supports_transactions: true,
            available: false,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::Redis,
            display_name: "Redis",
            scheme: "redis",
            default_port: Some(6379),
            supports_sql: false,
            supports_transactions: false,
            available: false,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::MongoDb,
            display_name: "MongoDB",
            scheme: "mongodb",
            default_port: Some(27017),
            supports_sql: false,
            supports_transactions: true,
            available: false,
        },
        DriverDescriptor {
            kind: ExtendedDriverKind::Oracle,
            display_name: "Oracle",
            scheme: "oracle",
            default_port: Some(1521),
            supports_sql: true,
            supports_transactions: true,
            available: false,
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
        assert!(
            list.iter()
                .any(|d| d.kind == ExtendedDriverKind::ClickHouse)
        );
        assert!(
            list.iter()
                .any(|d| d.kind == ExtendedDriverKind::Redis && !d.supports_sql)
        );
    }

    #[test]
    fn only_implemented_drivers_are_available() {
        for d in all_drivers() {
            let compiled = d
                .kind
                .driver_kind()
                .is_some_and(|k| crate::driver_for(k).is_some());
            assert_eq!(d.available, compiled, "{}", d.display_name);
        }
        let available: Vec<_> = available_drivers().map(|d| d.kind).collect();
        assert_eq!(
            available,
            [
                ExtendedDriverKind::Postgres,
                ExtendedDriverKind::MySql,
                ExtendedDriverKind::Sqlite
            ]
        );
        for planned in [
            ExtendedDriverKind::SqlServer,
            ExtendedDriverKind::MongoDb,
            ExtendedDriverKind::Redis,
            ExtendedDriverKind::ClickHouse,
            ExtendedDriverKind::DuckDb,
            ExtendedDriverKind::Oracle,
        ] {
            assert!(!available.contains(&planned));
        }
    }
}
