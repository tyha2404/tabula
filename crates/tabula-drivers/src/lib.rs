//! Database drivers implementing [`tabula_core::Driver`].

use std::sync::Arc;

use tabula_core::{Driver, DriverKind};

pub mod admin;
pub mod explain;
#[cfg(feature = "mysql")]
pub mod mysql;
#[cfg(feature = "postgres")]
pub mod postgres;
pub mod registry;
#[cfg(feature = "sqlite")]
pub mod sqlite;
#[cfg(feature = "tls")]
mod tls;

/// Return the driver for a database kind, if it is compiled in.
pub fn driver_for(kind: DriverKind) -> Option<Arc<dyn Driver>> {
    match kind {
        #[cfg(feature = "postgres")]
        DriverKind::Postgres => Some(Arc::new(postgres::PostgresDriver)),
        #[cfg(feature = "mysql")]
        DriverKind::MySql => Some(Arc::new(mysql::MySqlDriver)),
        #[cfg(feature = "sqlite")]
        DriverKind::Sqlite => Some(Arc::new(sqlite::SqliteDriver)),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

#[cfg(feature = "ssh")]
pub mod ssh;

/// Fill [`tabula_core::ColumnInfo::foreign_key`] from the foreign keys of the
/// same schema. Each column of a composite key points at its matching target
/// column; a column in several keys keeps the first one (by constraint name).
#[allow(dead_code)]
pub(crate) fn attach_foreign_keys(
    columns: &mut [tabula_core::ColumnInfo],
    fks: &[tabula_core::ForeignKeyInfo],
) {
    for column in columns.iter_mut() {
        column.foreign_key = fks
            .iter()
            .filter(|fk| fk.source_table == column.table && fk.source_column == column.name)
            .min_by(|a, b| a.constraint_name.cmp(&b.constraint_name))
            .map(|fk| tabula_core::ForeignKeyRef {
                target_schema: fk.target_schema.clone(),
                target_table: fk.target_table.clone(),
                target_column: fk.target_column.clone(),
            });
    }
}

/// Run `list_foreign_keys` for [`attach_foreign_keys`]; a failure (missing
/// privilege...) leaves the columns without references instead of failing
/// the column listing.
#[allow(dead_code)]
pub(crate) async fn with_foreign_keys(
    conn: &dyn tabula_core::Connection,
    schema: &str,
    mut columns: Vec<tabula_core::ColumnInfo>,
) -> Vec<tabula_core::ColumnInfo> {
    match conn.list_foreign_keys(schema).await {
        Ok(fks) => attach_foreign_keys(&mut columns, &fks),
        Err(e) => tracing::warn!("cannot list foreign keys of {schema}: {e}"),
    }
    columns
}

/// Open a connection, through `tunnel` when given (the connection then keeps
/// the tunnel alive).
pub async fn connect(
    config: &tabula_core::ConnectionConfig,
    #[cfg(feature = "ssh")] tunnel: Option<Arc<ssh::Tunnel>>,
) -> tabula_core::Result<Arc<dyn tabula_core::Connection>> {
    let driver = driver_for(config.kind).ok_or_else(|| {
        tabula_core::Error::Unsupported(format!("{} driver is not compiled in", config.kind))
    })?;
    #[cfg(feature = "ssh")]
    if let Some(tunnel) = tunnel {
        let inner = driver.connect(&ssh::through(config, &tunnel)).await?;
        return Ok(Arc::new(ssh::Tunneled {
            inner,
            _tunnel: tunnel,
        }));
    }
    driver.connect(config).await
}
