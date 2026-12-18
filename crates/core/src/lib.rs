//! Query execution and result storage. No UI here, so the app, benches and a
//! future MCP server can all share it.

pub mod auth;
pub mod check;
pub mod connections;
pub mod csv;
pub mod edit;
pub mod explain;
pub mod history;
pub mod layout;
pub mod params;
pub mod schema;
pub mod scripts;
pub mod session;
pub mod settings;
pub mod structure;
pub mod ssh;

mod pg;
mod query;
mod result;
mod sqlite;
mod tls;
#[cfg(test)]
mod tests;

pub use pg::Pg;
pub use session::Session;
pub use query::{Query, synthetic};
pub use result::{Chunk, Event, ResultSet};
pub use sqlite::sqlite;
pub use tls::{ClientCert, Trust};

pub use async_channel::{Receiver, Sender};
