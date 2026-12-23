//! Shared fixtures and singleton runtime state for tool endpoint tests.

pub mod discover_support;
mod test_support;

pub use test_support::*;
pub mod discover_syntax_support;
/// The on-point fixture of the end-to-end defect tests (slice 0c part 2).
pub mod on_point_fixture;

#[cfg(feature = "role-fixture")]
pub mod role_fixture;

#[cfg(feature = "role-fixture")]
pub mod declarations_fixture;
