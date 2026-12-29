//! Query execution and result storage. No UI here, so the app, benches and the
//! MCP server can all share it.

pub mod access;
pub mod activity;
pub mod auth;
pub mod check;
pub mod clients;
pub mod compare;
pub mod connections;
pub mod csv;
pub mod diagram;
pub mod dialect;
pub mod edit;
pub mod explain;
pub mod export;
pub mod find;
pub mod handoff;
pub mod history;
pub mod import;
pub mod layout;
pub mod log;
pub mod mask;
pub mod migrate;
pub mod params;
mod private;
pub mod proposals;
pub mod schema;
pub mod scripts;
pub mod session;
pub mod settings;
pub mod structure;
pub mod ssh;
pub mod transaction;
pub mod update;

mod drivers;
mod query;
mod result;
mod timeout;
mod tls;
#[cfg(test)]
mod tests;

pub use drivers::mysql::Mysql;
pub use drivers::pg::Pg;
pub use dialect::Dialect;
pub use session::Session;
pub use query::{Query, Stopper, synthetic};
pub use result::{Chunk, Event, ResultSet, fmt_count, row_count};
pub use drivers::sqlite::Sqlite;
pub use tls::{ClientCert, Trust};
pub use transaction::{Transaction, TxCommand, TxState};

pub use async_channel::{Receiver, Sender};
