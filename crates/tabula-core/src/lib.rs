//! Core types shared by every part of Tabula: connection configuration,
//! result values, and the [`Driver`] / [`Connection`] abstraction that each
//! database backend implements.

mod config;
mod driver;
mod error;
pub mod structured;
mod value;

pub use config::{
    ConnectionConfig, DriverKind, Environment, OPT_IDLE_IN_TRANSACTION_TIMEOUT, OPT_LOCK_TIMEOUT,
    OPT_STATEMENT_TIMEOUT, SessionTimeouts, SshAuth, SshConfig, SslMode,
};
pub use driver::{
    CancelHandle, Column, ColumnInfo, Connection, Driver, ForeignKeyInfo, ForeignKeyRef,
    QueryEvent, QueryStream, Row, TableInfo, TableKind,
};
pub use error::{Error, QueryError, Result};
pub use value::Value;
