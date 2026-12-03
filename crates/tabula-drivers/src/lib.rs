//! Database drivers implementing [`tabula_core::Driver`].

use std::sync::Arc;

use tabula_core::{Driver, DriverKind};

pub mod admin;
pub mod explain;
pub mod registry;
#[cfg(feature = "mysql")]
pub mod mysql;
#[cfg(feature = "postgres")]
pub mod postgres;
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
