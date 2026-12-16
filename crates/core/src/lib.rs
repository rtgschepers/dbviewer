//! DB Viewer core: app-state store, database drivers (PostgreSQL, MySQL, SQLite), metadata,
//! paging, staged changes, SQL tokenizer, export, .env import, fuzzy search, AI.
//! Pure Rust, no GPUI. All `Core` methods are blocking and thread safe: call them from
//! `cx.background_spawn(..)`, never on the UI thread.
//!
//! SHARED CONTRACT: `model.rs`, `error.rs` and the public signatures in this file. Additions are
//! fine; do not change existing signatures without a very good reason.
pub mod error;
pub mod model;
pub mod fuzzy;
pub mod sqltext;
pub mod copy;

mod core;

pub use crate::core::Core;
pub use error::{Error, ErrorCode, Result};
pub use model::*;
mod util;
mod store;
mod secrets;
mod order;
mod sqltok;
mod driver;
mod ssh;
mod conn;
mod meta;
mod query;
mod changes;
mod export;
mod envimport;
mod ai;
