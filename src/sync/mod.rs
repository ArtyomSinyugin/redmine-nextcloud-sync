// "SQLite" is a proper noun that doc_markdown would otherwise flag.
#![allow(clippy::doc_markdown)]

//! Desired-state reconciliation between Redmine and Nextcloud.
//!
//! Each cycle recomputes the full desired set of calendar objects from a
//! complete Redmine snapshot, then compares it against what is currently in the
//! calendar (and SQLite) to derive a minimal set of create/update/delete
//! operations. Deletions are only permitted after a *complete* snapshot.

mod planner;
mod reconciler;
pub mod runner;

pub use planner::{DesiredEvent, PlanInput, PlannedDelete, SyncPlan};
pub use reconciler::ReconcileResult;
pub use runner::{SyncOutcome, run_sync_once};
