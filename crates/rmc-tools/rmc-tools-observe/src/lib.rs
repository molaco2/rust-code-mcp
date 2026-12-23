//! Snapshot-bound observe endpoint reads.

pub use rmc_tools_common::{response, response_shape};
pub use rmc_tools_params_request as params;

pub mod observe;
pub use observe::observe;

#[cfg(any(test, feature = "test-support"))]
pub(crate) use rmc_tools_test_support as test_support;
