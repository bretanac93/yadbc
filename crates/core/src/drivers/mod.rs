//! One module per database. Each has the connection and its query loop, and
//! what the shared modules ([`crate::schema`], [`crate::structure`],
//! [`crate::explain`], [`crate::check`]) need from it, in files named after them.
//! [`crate::Session`] picks the module.

pub(crate) mod mysql;
pub(crate) mod pg;
pub(crate) mod sqlite;
