use super::*;
use rmc_graph_view::{NavigationTarget, Navigator};
use rmc_tools_test_support::declarations_fixture::DeclarationsFixture;

fn target(name: &str) -> NavigationTarget {
    NavigationTarget::QualifiedName(name.to_string())
}

fn rendered(view: &ContextView) -> RenderedContextView {
    RenderedContextView::from_view(
        view,
        &rmc_graph_view::ViewOptions::default(),
        &crate::RenderOptions::default(),
    )
}

/// On-point slice 4 removed the derive stopgap of slice 1: the build records no Declarations gap
/// for an audited derive, so every claim makes a lens `incomplete`, and the one diagnostic is
/// `coverage_incomplete` (no `derive_gaps_not_counted` line).
#[test]
fn every_declarations_claim_makes_a_lens_incomplete() {
    let claim = LensCoverage {
        capability: "declarations",
        scope: "module app".to_string(),
        state: "incomplete",
        gap_count: 2,
        step: None,
    };
    assert_eq!(lens_status(&[]), "ok");
    assert_eq!(lens_status(std::slice::from_ref(&claim)), "incomplete");

    let fixture = DeclarationsFixture::new("observe-coverage-every-claim");
    let nav = Navigator::new(&fixture.snapshot);
    let kept = nav
        .goto_target(target("app::dropped::kept"))
        .expect("goto kept");
    let mut view = rendered(&kept);
    view.set_lens_coverage("goto", vec![claim]);
    let json = serde_json::to_value(&view).expect("serialize view");
    assert_eq!(
        json["status"],
        rmc_tools_common::wire_shape::StatusFacts::of_word("incomplete").to_value(),
        "{json:#}"
    );
    assert_eq!(
        json["diagnostics"][0]["kind"], "coverage_incomplete",
        "{json:#}"
    );
    assert_eq!(
        json["diagnostics"].as_array().map(Vec::len),
        Some(1),
        "{json:#}"
    );
}

#[test]
fn a_lens_over_dropped_declarations_is_incomplete_and_a_complete_one_is_ok() {
    let fixture = DeclarationsFixture::new("observe-coverage-goto");
    let nav = Navigator::new(&fixture.snapshot);

    // `app::dropped` holds the dropped `Hidden`: the siblings of `kept` can miss it.
    let kept = nav
        .goto_target(target("app::dropped::kept"))
        .expect("goto kept");
    let claims = view_coverage(&fixture.snapshot, &kept, None, None);
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!(claims[0].capability, "declarations");
    assert_eq!(claims[0].scope, "module app::dropped");
    assert_eq!(claims[0].state, "incomplete");
    assert!(claims[0].gap_count >= 1, "{claims:?}");
    assert_eq!(lens_status(&claims), "incomplete");
    let mut view = rendered(&kept);
    view.set_lens_coverage("goto", claims);
    let json = serde_json::to_value(&view).expect("serialize view");
    assert_eq!(
        json["status"],
        rmc_tools_common::wire_shape::StatusFacts::of_word("incomplete").to_value()
    );
    let diagnostics = json["diagnostics"].as_array().expect("one diagnostic");
    assert_eq!(diagnostics.len(), 1, "{json:#}");
    assert_eq!(diagnostics[0]["kind"], "coverage_incomplete");
    assert_eq!(diagnostics[0]["lens"], "goto");
    assert_eq!(
        diagnostics[0]["capabilities"][0]["capability"],
        "declarations"
    );
    // On-point slice 6b (changed on purpose): the claim gives its scope; the message says what
    // can be missing, without naming the claims a second time.
    assert_eq!(
        diagnostics[0]["capabilities"][0]["scope"], "module app::dropped",
        "{json:#}"
    );
    assert!(
        diagnostics[0]["message"]
            .as_str()
            .is_some_and(|message| message.contains("a declaration of the listed scope")),
        "{json:#}"
    );

    // `tidy` has complete declarations: the lens is `ok`, with no diagnostic.
    let tidy = nav
        .goto_target(target("tidy::tidy_fn"))
        .expect("goto tidy_fn");
    let claims = view_coverage(&fixture.snapshot, &tidy, None, None);
    assert!(claims.is_empty(), "{claims:?}");
    let mut view = rendered(&tidy);
    view.set_lens_coverage("goto", claims);
    let json = serde_json::to_value(&view).expect("serialize view");
    assert_eq!(
        json["status"],
        rmc_tools_common::wire_shape::StatusFacts::of_word("ok").to_value()
    );
    assert!(json.get("diagnostics").is_none(), "{json:#}");

    // A module view lists the module's own declarations.
    let module = nav
        .goto_target(target("app::dropped"))
        .expect("goto module");
    let claims = view_coverage(&fixture.snapshot, &module, None, None);
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!(claims[0].scope, "module app::dropped");
}

#[test]
fn a_call_slice_reads_the_calls_of_its_focus() {
    let fixture = DeclarationsFixture::new("observe-coverage-calls");
    let nav = Navigator::new(&fixture.snapshot);
    let present = nav
        .goto_target(target("app::clean::present"))
        .expect("goto present");
    let calls = nav.show_callers(&present, 1).expect("show callers");
    let key = CoverageKey::new(
        ResolutionScope::SemanticNode(present.focus().node_id().expect("focus id")),
        SemanticCapability::Calls,
    );
    // The declarations of `app::clean` are complete, but the build stamps one gap of the dropped
    // `app::dropped::Hidden` in the same crate on the Calls of `app::clean::present`, so its call
    // slice is not proved.
    let Some(CoverageState::Incomplete { gaps }) = fixture
        .snapshot
        .coverage_state(&key)
        .expect("read calls state")
    else {
        panic!("the Calls of app::clean::present are incomplete in this fixture");
    };
    let claims = view_coverage(&fixture.snapshot, &calls, None, None);
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!(claims[0].capability, "calls");
    assert_eq!(claims[0].state, "incomplete");
    assert_eq!(claims[0].gap_count, gaps.len());
    assert_eq!(claims[0].scope, "item app::clean::present");
    assert_eq!(lens_status(&claims), "incomplete");
    // A goto view of the same item has no call slice, so it claims no calls.
    let claims = view_coverage(&fixture.snapshot, &present, None, None);
    assert!(
        claims.iter().all(|claim| claim.capability != "calls"),
        "{claims:?}"
    );
    // An unrelated crate (`tidy`) that `app` does not depend on is not invalidated by `app`'s gap.
    let tidy = nav
        .goto_target(target("tidy::tidy_fn"))
        .expect("goto tidy_fn");
    let tidy_calls = nav.show_callers(&tidy, 1).expect("show tidy callers");
    assert!(
        view_coverage(&fixture.snapshot, &tidy_calls, None, None).is_empty(),
        "unrelated crate `tidy` must stay complete"
    );
}

#[test]
fn a_trail_takes_the_worst_state_of_its_views() {
    let fixture = DeclarationsFixture::new("observe-coverage-trail");
    let nav = Navigator::new(&fixture.snapshot);

    // The incomplete view is the start view, and a `goto` replaces it (output-9 step 4): the
    // start view does not lead to the result, so the trail is `ok`. Its own status stays in
    // `steps[0]`.
    let steps = [rmc_graph_view::NavStep::Goto(target("tidy::tidy_fn"))];
    let views = nav
        .follow_trail_views(target("app::dropped::kept"), &steps)
        .expect("trail views");
    assert!(view_coverage(&fixture.snapshot, views.last().expect("last"), None, None).is_empty());
    let claims = trail_coverage(&fixture.snapshot, &views, &steps);
    assert!(claims.is_empty(), "{claims:?}");
    assert_eq!(lens_status(&claims), "ok");
    let records = trail_steps(&fixture.snapshot, &views, &steps, &RenderOptions::default());
    assert!(!records[0].complete);
    assert!(records[1].complete);

    // A step that reads from the incomplete start view (here `show_body`) keeps its claim (both
    // views make it; `set_lens_coverage` reports it once).
    let steps = [rmc_graph_view::NavStep::ShowBody];
    let views = nav
        .follow_trail_views(target("app::dropped::kept"), &steps)
        .expect("trail views");
    let claims = trail_coverage(&fixture.snapshot, &views, &steps);
    assert_eq!(
        claims.first().and_then(|claim| claim.step),
        Some(0),
        "{claims:?}"
    );
    assert_eq!(lens_status(&claims), "incomplete");

    // The incomplete view is the last step.
    let steps = [rmc_graph_view::NavStep::Goto(target("app::dropped::kept"))];
    let views = nav
        .follow_trail_views(target("tidy::tidy_fn"), &steps)
        .expect("trail views");
    let claims = trail_coverage(&fixture.snapshot, &views, &steps);
    assert_eq!(claims.len(), 1, "{claims:?}");
    assert_eq!(claims[0].step, Some(1));

    // Two complete views: `ok`.
    let steps = [rmc_graph_view::NavStep::Goto(target("tidy::tidy_fn"))];
    let views = nav
        .follow_trail_views(target("tidy::tidy_fn"), &steps)
        .expect("trail views");
    let claims = trail_coverage(&fixture.snapshot, &views, &steps);
    assert!(claims.is_empty(), "{claims:?}");
    assert_eq!(lens_status(&claims), "ok");
}

#[test]
fn the_same_claim_of_two_views_is_reported_once() {
    let fixture = DeclarationsFixture::new("observe-coverage-dedupe");
    let nav = Navigator::new(&fixture.snapshot);
    let steps = [rmc_graph_view::NavStep::ShowBody];
    let views = nav
        .follow_trail_views(target("app::dropped::kept"), &steps)
        .expect("trail views");
    // The start view and the body view list the same module.
    let claims = trail_coverage(&fixture.snapshot, &views, &steps);
    assert_eq!(claims.len(), 2, "{claims:?}");
    let mut view = rendered(views.last().expect("last"));
    view.set_lens_coverage("follow_trail", claims);
    let json = serde_json::to_value(&view).expect("serialize view");
    let capabilities = json["diagnostics"][0]["capabilities"]
        .as_array()
        .expect("capabilities");
    assert_eq!(capabilities.len(), 1, "{json:#}");
    assert_eq!(capabilities[0]["step"], 0);
}

/// The focal node's facts follow the rule that discover rows use (output-7 step 9): by default the
/// view carries one `coverage` summary and no `semantic_facts`; `include_coverage` also keeps the
/// node's own facts, without the parts that copy the summary. The lens status does not change.
#[test]
fn the_focal_node_carries_a_coverage_summary_and_its_facts_only_on_request() {
    let fixture = DeclarationsFixture::new("observe-coverage-facts");
    let nav = Navigator::new(&fixture.snapshot);
    let kept = nav
        .goto_target(target("app::dropped::kept"))
        .expect("goto kept");
    let view_options = rmc_graph_view::ViewOptions::default();
    let render = |include_coverage: Option<bool>| {
        let options = crate::RenderOptions::from_params(&crate::params::ReadViewOptionsParams {
            include_coverage,
            ..Default::default()
        });
        let mut view =
            RenderedContextView::from_snapshot(&kept, &view_options, &options, &fixture.snapshot)
                .expect("render");
        view.set_lens_coverage("goto", view_coverage(&fixture.snapshot, &kept, None, None));
        serde_json::to_value(&view).expect("serialize view")
    };

    // On-point slice 1 (proposal 7.1.2): by default `coverage` is one line, its state and its
    // distinct gap count; the whole block comes with `include_coverage`.
    let default = render(None);
    assert!(
        default["focal_node"].get("semantic_facts").is_none(),
        "{default:#}"
    );
    let coverage = &default["coverage"];
    assert!(coverage["state"].is_string(), "{default:#}");
    assert!(coverage["gap_count"].is_u64(), "{coverage:#}");
    assert_eq!(
        coverage.as_object().map(serde_json::Map::len),
        Some(2),
        "{coverage:#}"
    );

    let with_facts = render(Some(true));
    let full = &with_facts["coverage"];
    assert_eq!(full["rows"], 1, "{full:#}");
    assert_eq!(full["row_claim_gaps"], coverage["gap_count"], "{full:#}");
    assert!(full["node"].is_object(), "{full:#}");
    assert!(full.get("detail").is_none(), "{full:#}");
    // On-point slice 6b (changed on purpose; defect `11 I-18`, cut 13): `snapshot` is the short
    // graph fingerprint in both shapes; the full fingerprints go.
    assert!(
        full["snapshot"].as_str().is_some_and(|key| key.len() == 16),
        "{full:#}"
    );
    assert!(full.get("source_revision").is_none(), "{full:#}");
    let facts = &with_facts["focal_node"]["semantic_facts"];
    assert!(facts.is_object(), "{with_facts:#}");
    assert!(facts.get("snapshot").is_none(), "{facts:#}");
    assert!(facts.get("source_revision").is_none(), "{facts:#}");
    for claim in facts["coverage"].as_array().expect("coverage claims") {
        assert!(claim.get("accounting_available").is_none(), "{claim:#}");
        if claim["scope"]["kind"] == "semantic_node" {
            assert!(claim["scope"].get("node").is_none(), "{claim:#}");
        }
    }
    assert_eq!(with_facts["status"], default["status"]);
    assert_eq!(with_facts["diagnostics"], default["diagnostics"]);
    assert_eq!(
        default["status"],
        rmc_tools_common::wire_shape::StatusFacts::of_word("incomplete").to_value()
    );

    // `detail: debug` keeps the facts by default; an explicit `include_coverage: false` wins over
    // the preset (on-point defect `0a 10-10`).
    let debug = |include_coverage: Option<bool>| {
        crate::RenderOptions::from_params(&crate::params::ReadViewOptionsParams {
            detail: Some(crate::params::ReadViewDetailParam::Full),
            include_coverage,
            ..Default::default()
        })
    };
    assert!(debug(None).include_coverage);
    let debug_without = debug(Some(false));
    assert!(!debug_without.include_coverage);
    let mut view =
        RenderedContextView::from_snapshot(&kept, &view_options, &debug_without, &fixture.snapshot)
            .expect("render");
    view.set_lens_coverage("goto", view_coverage(&fixture.snapshot, &kept, None, None));
    let view = serde_json::to_value(&view).expect("serialize view");
    assert_eq!(view["coverage"], *coverage, "{view:#}");
    assert!(
        view["focal_node"].get("semantic_facts").is_none(),
        "{view:#}"
    );
}

/// Rows of one file share the claims of that file: with `include_coverage`, the first row gives
/// each claim (its gaps and census), and a later row keeps only its scope, capability, and state,
/// and names that row, so each gap and site shows one time.
#[test]
fn a_claim_that_an_earlier_row_gave_is_named_not_repeated() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['pair']\nresolver = '2'\n",
        ),
        (
            "pair/Cargo.toml",
            "[package]\nname = 'pair'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "pair/src/lib.rs",
            "#![no_implicit_prelude]\npub fn one() { two(); }\npub fn two() {}\n",
        ),
    ];
    let fixture = DeclarationsFixture::with_files("observe-coverage-census", FILES);
    let id = |name: &str| {
        fixture
            .snapshot
            .lookup_by_qualified_name(name)
            .expect("lookup")
            .expect("node")
            .0
    };
    // On-point slice 6b: by default the census of a claim has no hash lists (cut 13); the
    // internal accounting of `detail: debug` keeps them, and the claims are given once either way.
    let mut lean = crate::native_fact_reads::RowFactReader::new(
        &fixture.snapshot,
        crate::response_shape::RenderPolicy::default(),
        true,
        false,
    );
    let lean_first = lean
        .read(id("pair::one"), "pair::one")
        .expect("read")
        .expect("facts");
    // Second round (changed on purpose; report section 12, "shorten to item-level facts"): the
    // lean row gives its own claims only, with no census and no file-wide claims.
    assert!(
        !lean_first.to_string().contains("\"lookup_evidence\"")
            && lean_first.get("source_coverage").is_none()
            && !lean_first.to_string().contains("\"scope_accounting\""),
        "{lean_first:#}"
    );
    let mut facts = crate::native_fact_reads::RowFactReader::new(
        &fixture.snapshot,
        crate::response_shape::RenderPolicy {
            verbosity: crate::response_shape::Verbosity::Debug,
            ..Default::default()
        },
        true,
        false,
    );
    let first = facts
        .read(id("pair::one"), "pair::one")
        .expect("read")
        .expect("facts");
    let second = facts
        .read(id("pair::two"), "pair::two")
        .expect("read")
        .expect("facts");
    let claims = |row: &serde_json::Value| -> Vec<serde_json::Value> {
        row["source_coverage"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    let given = claims(&first);
    assert!(
        given
            .iter()
            .any(|claim| claim["scope_accounting"]["sites"].is_array()),
        "the first row gives its file's census: {first:#}"
    );
    assert!(
        given.iter().all(|claim| claim.get("see_row").is_none()),
        "{first:#}"
    );
    let named = claims(&second);
    assert_eq!(named.len(), given.len(), "{second:#}");
    for (claim, first_claim) in named.iter().zip(&given) {
        assert_eq!(claim["see_row"], 1, "{second:#}");
        assert_eq!(claim["qualified_name"], "pair::one", "{second:#}");
        assert_eq!(claim["scope"], first_claim["scope"], "{second:#}");
        assert_eq!(claim["capability"], first_claim["capability"], "{second:#}");
        assert_eq!(claim["state"], first_claim["state"], "{second:#}");
        assert!(claim.get("scope_accounting").is_none(), "{second:#}");
        assert!(claim.get("gaps").is_none(), "{second:#}");
    }
    // Without `include_coverage` nothing is rendered, and the summary is one line over both rows
    // (on-point slice 1, proposal 7.1.2): the gap count of the whole block that the reader with
    // `include_coverage` gives.
    let mut summary_only = crate::native_fact_reads::RowFactReader::new(
        &fixture.snapshot,
        crate::response_shape::RenderPolicy::default(),
        false,
        false,
    );
    assert!(
        summary_only
            .read(id("pair::one"), "pair::one")
            .expect("read")
            .is_none()
    );
    assert!(
        summary_only
            .read(id("pair::two"), "pair::two")
            .expect("read")
            .is_none()
    );
    let line = summary_only.summary().expect("summary");
    let block = facts.summary().expect("summary");
    assert_eq!(block["rows"], 2, "{block:#}");
    assert_eq!(
        line["gap_count"], block["row_claim_gaps"],
        "{line:#} {block:#}"
    );
    assert!(line["state"].is_string(), "{line:#}");
}

/// Output-7 step 10 on a real build: the typed sites of a call slice name their input scope once,
/// in `typed_calls.input_scopes`. By default the entry has no config and the response has no legacy
/// records; `include_coverage` adds the decoded config (no JSON inside strings) and the records. A
/// callees page keeps only the outgoing sites of its rows. The lens status does not change.
#[test]
fn a_call_slice_sends_its_input_scopes_once_and_pages_its_typed_sites() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['calls']\nresolver = '2'\n",
        ),
        (
            "calls/Cargo.toml",
            "[package]\nname = 'calls'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "calls/src/lib.rs",
            "#![no_implicit_prelude]\npub fn focus() { a(); b(); }\npub fn a() {}\npub fn b() {}\npub fn x() { focus(); }\n",
        ),
    ];
    let fixture = DeclarationsFixture::with_files("observe-typed-call-scopes", FILES);
    let nav = Navigator::new(&fixture.snapshot);
    let focus = nav.goto_target(target("calls::focus")).expect("goto focus");
    let calls = nav.show_callers(&focus, 1).expect("show callers");
    let view_options = rmc_graph_view::ViewOptions::default();
    // On-point slice 6b (changed on purpose; report section 11, cut 10): the typed call sites
    // come only with the internal accounting (`debug: true` or `detail: debug`).
    let plain = RenderedContextView::from_snapshot(
        &calls,
        &view_options,
        &crate::RenderOptions::from_params(&crate::params::ReadViewOptionsParams::default()),
        &fixture.snapshot,
    )
    .expect("render");
    let plain = serde_json::to_value(plain).expect("serialize view");
    assert!(plain["callgraph"].get("typed_calls").is_none(), "{plain:#}");
    let render = |include_coverage: Option<bool>| {
        let options = crate::RenderOptions::from_params(&crate::params::ReadViewOptionsParams {
            include_coverage,
            debug: Some(true),
            ..Default::default()
        });
        let mut view =
            RenderedContextView::from_snapshot(&calls, &view_options, &options, &fixture.snapshot)
                .expect("render");
        view.set_lens_coverage(
            "show_callers",
            view_coverage(&fixture.snapshot, &calls, None, None),
        );
        view
    };

    let default = serde_json::to_value(render(None)).expect("serialize view");
    let typed = &default["callgraph"]["typed_calls"];
    let outgoing = typed["outgoing"]["sites"]
        .as_array()
        .expect("outgoing sites");
    assert!(!outgoing.is_empty(), "{typed:#}");
    let incoming = typed["incoming"]["sites"]
        .as_array()
        .expect("incoming sites");
    assert!(!incoming.is_empty(), "{typed:#}");
    assert!(
        incoming
            .iter()
            .all(|site| site["caller"]["qualified_name"] == "calls::x"),
        "an incoming site names its caller: {typed:#}"
    );
    let entries = typed["input_scopes"]["entries"]
        .as_array()
        .expect("one table");
    assert_eq!(entries.len(), 1, "{typed:#}");
    assert_eq!(
        entries[0]["key"].as_str().map(str::len),
        Some(16),
        "{typed:#}"
    );
    assert_eq!(entries[0]["sites"], outgoing.len() + incoming.len());
    assert!(entries[0].get("config").is_none(), "{typed:#}");
    for site in outgoing.iter().chain(incoming) {
        assert!(
            site["origin"].get("input_scope").is_none(),
            "one scope: {site:#}"
        );
    }
    for direction in ["outgoing", "incoming"] {
        assert!(
            typed[direction].get("legacy_records").is_none(),
            "{typed:#}"
        );
        assert!(
            typed[direction]["legacy_record_count"].is_u64(),
            "{typed:#}"
        );
    }

    let full = serde_json::to_value(render(Some(true))).expect("serialize view");
    let entry = &full["callgraph"]["typed_calls"]["input_scopes"]["entries"][0];
    assert_eq!(entry["key"], entries[0]["key"]);
    assert!(entry["config"].is_object(), "{entry:#}");
    assert!(
        entry["source"].is_array(),
        "the source tuple is decoded: {entry:#}"
    );
    fn no_json_text(value: &serde_json::Value) -> bool {
        match value {
            serde_json::Value::String(text) => {
                !((text.starts_with('[') || text.starts_with('{'))
                    && serde_json::from_str::<serde_json::Value>(text).is_ok())
            }
            serde_json::Value::Array(items) => items.iter().all(no_json_text),
            serde_json::Value::Object(map) => map.values().all(no_json_text),
            _ => true,
        }
    }
    assert!(no_json_text(entry), "{entry:#}");
    assert!(full["callgraph"]["typed_calls"]["incoming"]["legacy_records"].is_array());
    assert_eq!(full["status"], default["status"]);
    assert_eq!(full["diagnostics"], default["diagnostics"]);

    // A callees page of one row keeps the outgoing sites of that row (and any site that no row
    // lists), and no incoming sites.
    let mut paged = render(None);
    paged
        .apply_call_page(
            crate::params::CallListParam::Callees,
            0,
            1,
            64 * 1024,
            |next| Some(next.to_string()),
        )
        .expect("call page");
    let paged = serde_json::to_value(&paged).expect("serialize view");
    let typed = &paged["callgraph"]["typed_calls"];
    assert!(typed.get("incoming").is_none(), "{typed:#}");
    let rows = paged["callgraph"]["callees"]
        .as_array()
        .expect("callee rows");
    assert_eq!(rows.len(), 1, "{paged:#}");
    let page_sites = typed["outgoing"]["sites"].as_array().expect("page sites");
    assert!(page_sites.len() < outgoing.len(), "{typed:#}");
    assert_eq!(typed["outgoing"]["returned"], page_sites.len());
    assert_eq!(typed["outgoing"]["truncated"], true);
    assert_eq!(paged["status"], default["status"]);
}

/// Step 11 (output-7): a census site gives `evidence` only when the evidence is a different
/// reference than the site. The full read form (`read_node`, as the compatibility tools and the
/// debug views use it) follows the same rule as the row form.
#[test]
fn a_census_site_gives_no_evidence_that_repeats_the_site() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['pair']\nresolver = '2'\n",
        ),
        (
            "pair/Cargo.toml",
            "[package]\nname = 'pair'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "pair/src/lib.rs",
            "#![no_implicit_prelude]\npub fn one() { two(); }\npub fn two() {}\n",
        ),
    ];
    let fixture = DeclarationsFixture::with_files("observe-coverage-evidence", FILES);
    let (id, _) = fixture
        .snapshot
        .lookup_by_qualified_name("pair::one")
        .expect("lookup")
        .expect("node");
    let full = crate::native_fact_reads::read_node(
        &fixture.snapshot,
        id,
        rmc_graph_query::semantic_facts::SemanticReadLimits::default(),
        &crate::response_shape::RenderPolicy::default(),
        false,
    )
    .expect("read_node");
    let mut sites = Vec::new();
    collect_census_sites(&full, &mut sites);
    assert!(
        !sites.is_empty(),
        "the full read gives the file's census: {full:#}"
    );
    for site in &sites {
        if let Some(evidence) = site.get("evidence") {
            assert!(!evidence.is_null(), "{site:#}");
            assert_ne!(evidence, &site["site"], "{site:#}");
        }
    }
}

fn collect_census_sites(value: &serde_json::Value, out: &mut Vec<serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(serde_json::Value::Array(sites)) = map.get("sites")
                && map.contains_key("accounted_site_count")
            {
                out.extend(sites.iter().cloned());
            }
            map.values()
                .for_each(|child| collect_census_sites(child, out));
        }
        serde_json::Value::Array(items) => items
            .iter()
            .for_each(|item| collect_census_sites(item, out)),
        _ => {}
    }
}

/// Final-review `03/I-3`: when `status.complete` is true and `include_coverage` is false, the
/// default view omits the all-capabilities `coverage` one-liner so unrelated Call/Reference/Type
/// gaps do not display `coverage: { state: "incomplete" }` next to `status.complete: true`.
/// Explicit `include_coverage: true` still returns the full `coverage` block and `semantic_facts`.
#[test]
fn complete_default_view_omits_contradictory_coverage_one_liner() {
    let fixture = DeclarationsFixture::new("observe-coverage-complete-omits-line");
    let nav = Navigator::new(&fixture.snapshot);
    let clean = nav
        .goto_target(target("tidy::tidy_fn"))
        .expect("goto tidy_fn");
    let view_options = rmc_graph_view::ViewOptions::default();

    let default_options =
        crate::RenderOptions::from_params(&crate::params::ReadViewOptionsParams {
            include_coverage: None,
            ..Default::default()
        });
    let mut default_view = RenderedContextView::from_snapshot(
        &clean,
        &view_options,
        &default_options,
        &fixture.snapshot,
    )
    .expect("render default");
    default_view.set_lens_coverage("goto", view_coverage(&fixture.snapshot, &clean, None, None));
    let default_json = serde_json::to_value(&default_view).expect("serialize default");
    assert_eq!(
        default_json["status"],
        rmc_tools_common::wire_shape::StatusFacts::of_word("ok").to_value(),
        "{default_json:#}"
    );
    assert!(
        default_json.get("coverage").is_none(),
        "default complete view must not emit contradictory coverage one-liner: {default_json:#}"
    );

    let opt_in_options = crate::RenderOptions::from_params(&crate::params::ReadViewOptionsParams {
        include_coverage: Some(true),
        ..Default::default()
    });
    let mut opt_in_view = RenderedContextView::from_snapshot(
        &clean,
        &view_options,
        &opt_in_options,
        &fixture.snapshot,
    )
    .expect("render opt-in");
    opt_in_view.set_lens_coverage("goto", view_coverage(&fixture.snapshot, &clean, None, None));
    let opt_in_json = serde_json::to_value(&opt_in_view).expect("serialize opt-in");
    assert_eq!(
        opt_in_json["status"],
        rmc_tools_common::wire_shape::StatusFacts::of_word("ok").to_value(),
        "{opt_in_json:#}"
    );
    assert!(
        opt_in_json["coverage"].is_object(),
        "include_coverage=true must still return the full coverage block: {opt_in_json:#}"
    );
    assert!(
        opt_in_json["focal_node"]["semantic_facts"].is_object(),
        "{opt_in_json:#}"
    );
}

/// Defect `7a-1` (directional half): a callers-only trail ignores `in_focus` call gaps inside the
/// focus body (which can only hide callees, never callers), while a callees-only trail still
/// reports them.
#[test]
fn callers_only_trail_ignores_in_focus_callee_gaps() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['dir']\nresolver = '2'\n",
        ),
        (
            "dir/Cargo.toml",
            "[package]\nname = 'dir'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "dir/src/lib.rs",
            "pub fn focus(f: fn()) { f(); }\npub fn caller() { focus(noop); }\nfn noop() {}\n",
        ),
    ];
    let fixture = DeclarationsFixture::with_files("observe-coverage-call-direction", FILES);
    let nav = Navigator::new(&fixture.snapshot);
    let focus_view = nav.goto_target(target("dir::focus")).expect("goto focus");
    let callers_claims = view_coverage(
        &fixture.snapshot,
        &focus_view,
        Some(rmc_graph_view::TrailKind::Callers),
        Some(1),
    );
    assert!(
        callers_claims.iter().all(|c| c.capability != "calls"),
        "in-focus indirect call `f()` cannot hide a caller: {callers_claims:?}"
    );
    let callees_claims = view_coverage(
        &fixture.snapshot,
        &focus_view,
        Some(rmc_graph_view::TrailKind::Callees),
        Some(1),
    );
    assert!(
        callees_claims.iter().any(|c| c.capability == "calls"),
        "in-focus indirect call `f()` can hide a callee: {callees_claims:?}"
    );
}

#[test]
fn climbed_callers_coverage_checks_frontier_nodes() {
    const FILES: &[(&str, &str)] = &[
        (
            "Cargo.toml",
            "[workspace]\nmembers = ['climb_cov']\nresolver = '2'\n",
        ),
        (
            "climb_cov/Cargo.toml",
            "[package]\nname = 'climb_cov'\nversion = '0.1.0'\nedition = '2021'\n",
        ),
        (
            "climb_cov/src/lib.rs",
            r#"pub trait Runner {
    fn run(&self);
}
pub struct Worker;
impl Runner for Worker {
    fn run(&self) {
        leaf();
    }
}
pub fn leaf() {}
pub fn dispatch(r: &dyn Runner) {
    r.run();
}
pub fn direct() {
    Worker.run();
}
"#,
        ),
    ];
    let fixture = DeclarationsFixture::with_files("observe-coverage-climbed-frontier", FILES);
    let nav = Navigator::new(&fixture.snapshot);
    let steps = [
        rmc_graph_view::NavStep::FollowTrail(rmc_graph_view::TrailKind::Callers),
        rmc_graph_view::NavStep::FollowTrail(rmc_graph_view::TrailKind::Callers),
    ];
    let views = nav
        .follow_trail_views(target("climb_cov::leaf"), &steps)
        .expect("climb leaf");
    assert_eq!(views.len(), 3);
    assert!(
        !views[2].trail_frontier().is_empty(),
        "hop 2 view must record expanded frontier nodes"
    );

    // Hop 1 (`leaf`) has no `possible_caller` gap because only `<Worker as Runner>::run` calls it
    // directly; hop 2 expands frontier node `<Worker as Runner>::run` whose `dispatch(r: &dyn Runner)`
    // dynamic dispatch creates a `possible_caller` gap on that frontier node.
    let hop1_claims = view_coverage(
        &fixture.snapshot,
        &views[1],
        Some(rmc_graph_view::TrailKind::Callers),
        Some(1),
    );
    assert!(
        hop1_claims.iter().all(|c| c.capability != "calls"),
        "hop 1 on leaf should have complete call coverage: {hop1_claims:?}"
    );
    let hop2_claims = view_coverage(
        &fixture.snapshot,
        &views[2],
        Some(rmc_graph_view::TrailKind::Callers),
        Some(2),
    );
    assert!(
        hop2_claims
            .iter()
            .any(|c| c.capability == "calls" && c.scope.contains("Runner>::run")),
        "hop-2 coverage must audit frontier node <Worker as Runner>::run: {hop2_claims:?}"
    );

    let step_records = trail_steps(&fixture.snapshot, &views, &steps, &RenderOptions::default());
    assert_eq!(step_records[0].hop, None);
    assert_eq!(step_records[1].hop, None);
    assert_eq!(step_records[2].hop, Some(2));
}

#[test]
fn trail_steps_respects_shows_neighbors_and_sibling_eligibility() {
    let fixture = DeclarationsFixture::single_crate(
        "observe-coverage-issue-25",
        "demo",
        &[(
            "src/lib.rs",
            "pub fn alpha() { beta(); }\npub fn beta() {}\npub fn gamma() {}\n",
        )],
    );
    let nav = Navigator::new(&fixture.snapshot);
    let steps = [
        NavStep::ShowBody,
        NavStep::ShowCallers(1),
        NavStep::FollowTrail(TrailKind::Callers),
    ];
    let views = nav
        .follow_trail_views(target("demo::alpha"), &steps)
        .expect("trail views");
    let raw_total = views[0].neighbors().len();
    let non_sibling = views[0]
        .neighbors()
        .iter()
        .filter(|slot| slot.kind() != rmc_graph_view::NeighborKind::Sibling)
        .count();
    assert!(
        non_sibling > 0 && non_sibling < raw_total,
        "fixture must include both sibling and non-sibling neighbors: {non_sibling}/{raw_total}"
    );

    // Omitted neighbors: step 0 reports `count_only` and excludes siblings;
    // surviving body/callgraph/trail steps still report `response`.
    let omitted = RenderOptions {
        neighbor_limit: Some(0),
        include_siblings: false,
        ..RenderOptions::default()
    };
    let recs = trail_steps(&fixture.snapshot, &views, &steps, &omitted);
    assert_eq!(recs[0].result, "neighbors");
    assert_eq!(recs[0].result_at, "count_only");
    assert_eq!(recs[0].result_count, non_sibling);
    assert_eq!(recs[1].result_at, "response");
    assert_eq!(recs[2].result_at, "response");
    assert_eq!(recs[3].result_at, "response");

    // `neighbor_limit = 0` with `include_siblings = true` still emits
    // `count_only` while counting siblings in `result_count`.
    let omitted_with_sib = RenderOptions {
        neighbor_limit: Some(0),
        include_siblings: true,
        ..RenderOptions::default()
    };
    let recs_sib = trail_steps(&fixture.snapshot, &views, &steps, &omitted_with_sib);
    assert_eq!(recs_sib[0].result_at, "count_only");
    assert_eq!(recs_sib[0].result_count, raw_total);

    // Shown neighbors (without vs with siblings): step 0 reports `response`
    // and its `result_count` matches rendered `neighbors` parity.
    for (include_siblings, expected) in [(false, non_sibling), (true, raw_total)] {
        let shown = RenderOptions {
            neighbor_limit: Some(10),
            include_siblings,
            ..RenderOptions::default()
        };
        let recs = trail_steps(&fixture.snapshot, &views, &steps, &shown);
        let view = RenderedContextView::from_view(
            views.last().expect("last view"),
            &rmc_graph_view::ViewOptions::default(),
            &shown,
        );
        let rendered_count = view.neighbors.as_ref().expect("rendered neighbors").len();
        assert_eq!(recs[0].result_at, "response");
        assert_eq!(recs[0].result_count, expected);
        assert_eq!(recs[0].result_count, rendered_count);
    }

    // Superseded body/callgraph/trail keep `step`; a final `goto` follows
    // `shows_neighbors()`, while superseded step 0 stays `count_only`.
    let goto_steps = [
        NavStep::ShowBody,
        NavStep::ShowCallers(1),
        NavStep::FollowTrail(TrailKind::Callers),
        NavStep::Goto(target("demo::beta")),
    ];
    let goto_views = nav
        .follow_trail_views(target("demo::alpha"), &goto_steps)
        .expect("goto trail views");
    let recs_omitted = trail_steps(&fixture.snapshot, &goto_views, &goto_steps, &omitted);
    assert_eq!(recs_omitted[0].result_at, "count_only");
    assert_eq!(recs_omitted[1].result_at, "step");
    assert_eq!(recs_omitted[2].result_at, "step");
    assert_eq!(recs_omitted[3].result_at, "step");
    assert_eq!(recs_omitted[4].result_at, "count_only");

    let recs_shown = trail_steps(
        &fixture.snapshot,
        &goto_views,
        &goto_steps,
        &RenderOptions::default(),
    );
    assert_eq!(recs_shown[0].result_at, "count_only");
    assert_eq!(recs_shown[4].result_at, "response");
}

#[test]
fn issue_26_node_scope_matches_node_kind_and_module_dependency_claims() {
    assert_eq!(node_kind_scope_label(NodeKind::Item), "item");
    assert_eq!(node_kind_scope_label(NodeKind::Module), "module");
    assert_eq!(node_kind_scope_label(NodeKind::Crate), "crate");
    assert_eq!(node_kind_scope_label(NodeKind::Workspace), "workspace");
    assert_eq!(
        node_kind_scope_label(NodeKind::ExternalSymbol),
        "external_symbol"
    );

    let fixture = DeclarationsFixture::single_crate(
        "observe-coverage-node-scope",
        "demo",
        &[("src/lib.rs", "pub fn alpha() {}\n")],
    );
    let txn = fixture.snapshot.read_txn().expect("read txn");
    let mut seen = std::collections::BTreeMap::new();
    for row in txn.nodes().expect("nodes") {
        let (id, node) = row.expect("node row");
        seen.entry(node_kind_scope_label(node.kind))
            .or_insert((id, node.qualified_name));
    }
    drop(txn);
    for expected_kind in ["workspace", "crate", "module", "item"] {
        let (id, qname) = seen
            .get(expected_kind)
            .unwrap_or_else(|| panic!("fixture missing {expected_kind} node"));
        assert_eq!(
            node_scope(&fixture.snapshot, *id),
            format!("{expected_kind} {qname}")
        );
    }
    let (mod_id, mod_name) = seen.get("module").expect("module node");
    let claim = node_capability(
        &fixture.snapshot,
        *mod_id,
        SemanticCapability::Calls,
        "calls",
        Some(1),
    )
    .expect("module has no Calls coverage key -> unavailable claim");
    assert_eq!(claim.scope, format!("module {mod_name}"));

    let missing = NodeId::from_raw_bytes([0xab; 32]);
    assert_eq!(
        node_scope(&fixture.snapshot, missing),
        format!("item {}", missing.to_hex())
    );
}

#[test]
fn location_coverage_matches_view_coverage_across_scales_and_gaps() {
    let fixture = DeclarationsFixture::new("observe-location-coverage-parity");
    let nav = Navigator::new(&fixture.snapshot);

    let targets = [
        ("workspace", NavigationTarget::Location(Location::Workspace)),
        ("crate_app", target("app")),
        ("crate_tidy", target("tidy")),
        ("module_incomplete", target("app::dropped")),
        ("module_complete", target("tidy")),
        ("item_incomplete_mod", target("app::dropped::kept")),
        ("item_complete_mod", target("tidy::tidy_fn")),
        (
            "file_incomplete",
            NavigationTarget::FilePath("app/src/dropped.rs".into()),
        ),
        (
            "file_complete",
            NavigationTarget::FilePath("tidy/src/lib.rs".into()),
        ),
    ];

    for (label, nav_target) in targets {
        let view = nav
            .goto_target(nav_target)
            .unwrap_or_else(|e| panic!("{label}: goto_target: {e}"));
        let expected = view_coverage(&fixture.snapshot, &view, None, Some(0));
        let actual = location_coverage(&fixture.snapshot, view.focus(), Some(0));
        assert_eq!(actual, expected, "{label}: step-0 coverage mismatch");
    }

    // Body focus also matches `view_coverage` with `trail = None`.
    let kept = nav
        .goto_target(target("app::dropped::kept"))
        .expect("goto kept");
    let body = nav.zoom_in(&kept).expect("zoom into body");
    assert_eq!(
        location_coverage(&fixture.snapshot, body.focus(), Some(0)),
        view_coverage(&fixture.snapshot, &body, None, Some(0)),
        "body step-0 coverage mismatch"
    );
    // Confirm the incomplete module actually produced a non-empty step-0 claim (non-vacuous test).
    let incomplete_claims = location_coverage(&fixture.snapshot, kept.focus(), Some(0));
    assert_eq!(incomplete_claims.len(), 1, "{incomplete_claims:?}");
    assert_eq!(incomplete_claims[0].step, Some(0));
    assert_eq!(incomplete_claims[0].scope, "module app::dropped");
    assert_eq!(incomplete_claims[0].state, "incomplete");
}
