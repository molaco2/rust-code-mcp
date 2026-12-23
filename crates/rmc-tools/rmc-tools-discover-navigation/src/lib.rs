//! Discovery read services with shared request and response contracts.

pub use rmc_tools_common::{native_fact_reads, response, response_shape};
pub use rmc_tools_params_request as params;
mod attribute_match;
pub mod discover;
mod outline_contents;
mod whole_file_contents;
pub use discover::*;
