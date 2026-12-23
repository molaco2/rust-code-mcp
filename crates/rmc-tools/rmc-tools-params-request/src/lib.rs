//! Endpoint request schemas and parsing guidance.

mod audit_params;
mod codemap_params;
mod discover_params;
mod guidance_params;
mod indexing_params;
pub mod params;
pub mod request_error;
mod workspace_params;
pub use params::*;
pub use request_error::{
    DISCOVER_TOP_LEVEL, OBSERVE_TOP_LEVEL, RequestError, TARGET_KIND_VALUES, conflicting_fields,
    is_v2_error, missing_field, option_not_applicable, request_error, request_field_path,
};
