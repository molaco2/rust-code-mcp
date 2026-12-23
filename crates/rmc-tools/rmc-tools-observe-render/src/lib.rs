//! Observe wire views and bounded rendering.

pub use rmc_tools_common::{native_fact_reads, response_shape};
pub use rmc_tools_params_request as params;

mod observe_render;
pub use observe_render::{
    LensCoverage, RenderOptions, RenderedContextView, RenderedTrailStep, clamp_notice,
    depth_without_trees_notice, lens_status, location_coverage, trail_coverage, trail_steps,
    view_coverage,
};

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub use observe_render::native_call_coverage_for_test;
