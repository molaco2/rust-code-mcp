//! Minimal shared render policy for shaping canonical read-verb responses.
//!
//! This is deliberately NOT a generic response-composer framework. It is the
//! smallest shared surface needed by the observe payload work:
//!
//! - [`RenderPolicy`] carries the three knobs endpoint renderers key off.
//! - [`Verbosity`] is an **internal** payload level behind the user-facing
//!   `detail: overview|inspect|debug` observe presets on
//!   [`ReadViewOptionsParams`](crate::params::ReadViewOptionsParams). The
//!   former `minimal|compact|full` spellings remain wire aliases.
//! - [`IdStyle`] plus [`render_node_id`] form the single chokepoint through
//!   which raw [`NodeId`] hex may reach a response.
//!
//! `observe` adopts this first (ID leakage, then payload caps); `discover`
//! only after observe proves the policy useful.

use rmc_graph_model::NodeId;

use crate::params::{ReadViewDetailParam, ReadViewIdStyleParam, ReadViewOptionsParams};

/// Number of hex characters emitted for [`IdStyle::Short`].
///
/// A `NodeId` is a 32-byte SHA-256 digest, so 8 hex chars (4 bytes) is a
/// human-scannable disambiguator, not a resolvable identifier. Public so
/// renderers of non-`NodeId` digests (e.g. observe cluster ids) can apply the
/// same short-prefix policy.
pub const SHORT_ID_HEX_LEN: usize = 8;

/// Shared knobs a renderer consults when serializing a read-verb response.
///
/// Field semantics:
/// - `verbosity`: how much payload to include (list caps, map-pane, exports).
/// - `id_style`: how raw graph IDs are rendered at the [`render_node_id`]
///   chokepoint.
/// - `debug`: raw-internals override. When `true`, the ID chokepoint behaves
///   as [`IdStyle::Full`] regardless of `id_style`; later PRs may also use it
///   to gate diagnostic internals (fingerprints, token cost).
///
/// The `Default` impl encodes the intended post-hard-cut defaults for the
/// observe work (PR-5/PR-6): leanest payload, no raw IDs, no debug internals.
/// `observe` consumes it via [`RenderPolicy::from_read_view_params`]; a PR
/// that wires it into another endpoint must update that endpoint's test
/// expectations in the same change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RenderPolicy {
    pub verbosity: Verbosity,
    pub id_style: IdStyle,
    pub debug: bool,
}

impl RenderPolicy {
    /// Build the policy from the shared read-view options params (the observe
    /// user-facing knobs): `detail` → [`Verbosity`] (an omitted `detail` is
    /// the PR-6 hard cut to [`Verbosity::Overview`]; explicit `debug` keeps
    /// the [`Verbosity::Debug`] firehose), `ids` → [`IdStyle`] (defaults to
    /// [`IdStyle::Hidden`]), `debug` → raw-internals override (defaults off).
    #[must_use]
    pub fn from_read_view_params(params: &ReadViewOptionsParams) -> Self {
        Self {
            verbosity: params.detail.map(Verbosity::from).unwrap_or_default(),
            id_style: IdStyle::from(params.ids.unwrap_or_default()),
            debug: params.debug.unwrap_or(false),
        }
    }

    /// Whether the response carries the internal accounting of the tools: the typed call sites,
    /// the proof flags of the call coverage, the salience counters of a zoom pick (on-point slice
    /// 6b). Only `detail: debug` or `debug: true` asks for them.
    #[must_use]
    pub fn shows_internals(&self) -> bool {
        self.debug || self.verbosity == Verbosity::Debug
    }

    /// The ID style the [`render_node_id`] chokepoint actually applies:
    /// `debug: true` forces [`IdStyle::Full`] regardless of `id_style`.
    /// Public so renderers of non-`NodeId` digests apply the same override.
    #[must_use]
    pub fn effective_id_style(&self) -> IdStyle {
        if self.debug {
            IdStyle::Full
        } else {
            self.id_style
        }
    }
}

/// Internal payload-size level. Ordered: `Overview < Inspect < Debug`.
///
/// This is not user-facing and derives no serde: callers construct it from
/// the `detail: overview|inspect|debug` knob via the [`From`] impl below, or
/// from endpoint defaults. [`Verbosity::Debug`] is a *payload* level (the
/// explicit `detail: debug` expansion); it is distinct from
/// [`RenderPolicy::debug`], which force-exposes raw internals.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Verbosity {
    /// Leanest useful payload; the default when `detail` is omitted (PR-6
    /// hard cut). Capped lists, no map-pane, no map-pane key.
    #[default]
    Overview,
    /// Moderate expansion (`detail: inspect`): mid caps plus the map-pane
    /// and its key.
    Inspect,
    /// Everything (`detail: debug`): no list caps, map-pane, key, call trees.
    Debug,
}

/// Order-preserving mapping from the user-facing detail presets.
///
/// `overview`, `inspect`, `debug` are strictly ordered by payload size, as are
/// the internal levels, so the mapping preserves each preset's semantics.
/// The legacy aliases map through the same Rust variants.
impl From<ReadViewDetailParam> for Verbosity {
    fn from(detail: ReadViewDetailParam) -> Self {
        match detail {
            ReadViewDetailParam::Minimal => Verbosity::Overview,
            ReadViewDetailParam::Compact => Verbosity::Inspect,
            ReadViewDetailParam::Full => Verbosity::Debug,
        }
    }
}

/// How raw graph IDs are rendered in a response.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IdStyle {
    /// Emit no ID at all; the intended default once observe adopts it.
    #[default]
    Hidden,
    /// Emit the first [`SHORT_ID_HEX_LEN`] hex chars. A `discover` or `observe`
    /// target accepts them as `node_id` when no other node id starts with them.
    Short,
    /// Emit the full 64-char hex digest.
    Full,
}

/// One-to-one mapping from the user-facing `ids` wire knob.
impl From<ReadViewIdStyleParam> for IdStyle {
    fn from(style: ReadViewIdStyleParam) -> Self {
        match style {
            ReadViewIdStyleParam::Hidden => IdStyle::Hidden,
            ReadViewIdStyleParam::Short => IdStyle::Short,
            ReadViewIdStyleParam::Full => IdStyle::Full,
        }
    }
}

/// The single chokepoint through which a [`NodeId`] may reach a response.
///
/// - [`IdStyle::Hidden`] → `None`
/// - [`IdStyle::Short`] → first [`SHORT_ID_HEX_LEN`] hex chars
/// - [`IdStyle::Full`] → full [`NodeId::to_hex`]
/// - `policy.debug == true` forces the `Full` behavior regardless of
///   `policy.id_style`.
pub fn render_node_id(id: &NodeId, policy: &RenderPolicy) -> Option<String> {
    match policy.effective_id_style() {
        IdStyle::Hidden => None,
        IdStyle::Short => {
            let mut hex = id.to_hex();
            hex.truncate(SHORT_ID_HEX_LEN);
            Some(hex)
        }
        IdStyle::Full => Some(id.to_hex()),
    }
}

#[cfg(test)]
#[path = "../tests/response_shape_tests.rs"]
mod tests;
