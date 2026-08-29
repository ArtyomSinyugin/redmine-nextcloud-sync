// "SQLite" is a proper noun that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Local synchronization state backed by SQLite.
//!
//! The database is a cache and journal, **not** the source of truth: Redmine
//! defines the desired state and Nextcloud is the rendered projection. Losing
//! or corrupting this file must never cause the service to delete foreign
//! calendar objects; it only degrades change detection (extra `PUT`s).

mod migrations;
mod repository;

pub use repository::{ManagedObject, RunCounters, RunRecord, StateError, StateRepository};
