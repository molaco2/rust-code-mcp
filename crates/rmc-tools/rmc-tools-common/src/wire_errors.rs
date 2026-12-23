//! One error shape for `discover` and `observe`.
//!
//! All structured error constructors (`RequestError`, `request_error`, `option_not_applicable`,
//! `conflicting_fields`, `missing_field`, `is_v2_error`, `fix_parses`) live in
//! `rmc-tools-params-request` and are re-exported here so `discover`, `observe`, and request
//! parsing emit envelope-v2 RPC errors directly with zero router post-shaping.

pub use rmc_tools_params_request::fix_parses;
pub use rmc_tools_params_request::request_error::{
    RequestError, TARGET_KIND_VALUES, conflicting_fields, is_v2_error, missing_field,
    option_not_applicable, request_error,
};

#[cfg(test)]
#[path = "../tests/wire_errors_tests.rs"]
mod tests;
