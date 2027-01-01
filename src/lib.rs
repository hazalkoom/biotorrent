//! Rustorrent core library crate.
//!
//! This crate follows a 4-layer modular monolith architecture so business rules stay isolated
//! from I/O, databases, and GUI frameworks:
//!
//! - [`domain`]: pure types, invariants, and state transitions (zero I/O or external dependencies).
//! - [`application`]: use cases and port traits that coordinate domain objects.
//! - [`adapters`]: concrete implementations of application ports (storage, HTTP, torrent, OS).
//! - [`ui`]: thin presentation helpers and view rendering that never touch I/O directly.
//!
//! Dependency rule: `ui` -> `application` -> `domain`, and `adapters` -> `application` -> `domain`.
//! `domain` must never import from `application`, `adapters`, or `ui`.

pub mod adapters;
pub mod application;
pub mod domain;
pub mod ui;

#[cfg(test)]
pub(crate) mod test_support;
