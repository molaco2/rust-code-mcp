//! The tool schemas of `discover` and `observe` (on-point slice 6b, proposal 12, "Schema diet").
//!
//! - **`tools/list`** sends the lean schema ([`lean_input_schema`]): every option that selects
//!   the answer, with the first sentence of its description; no JSON-Schema noise (`$schema`,
//!   `title`, `format`, `nullable`, null defaults, `anyOf` with `null`); the five `observe` lens
//!   parameter blocks on one shared base (`ObserveCommon`); and no tuning knob (list limits,
//!   `budget`, ids, the map pane, the scan caps, ...). A lean parameter object leaves out
//!   `additionalProperties`, so a client that validates still sends a knob.
//! - **`tool_schema(name)`** sends the full schema (every option, every description), the
//!   `guide` (the long description that `tools/list` no longer sends) and `response_fields` (what
//!   each response field means).

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};

use rmc_tools_params_request::{DiscoverParams, ObserveParams};
use rmcp::model::JsonObject;
use serde_json::{Map, Value, json};

/// The tuning knobs of `observe`: they shape the size of a view, not what it answers.
const OBSERVE_TUNING: &[&str] = &[
    "allow_stale_snapshot",
    "body_line_limit",
    "budget",
    "callsite_limit",
    "debug",
    "exports_limit",
    "ids",
    "include_exports",
    "include_map_pane",
    "include_siblings",
    "include_target_kinds",
    "known_map_pane_key",
    "neighbor_limit",
    "trail_limit",
];

/// The tuning knobs of `discover`: scan caps, cost controls and deprecated aliases.
const DISCOVER_TUNING: &[&str] = &[
    "allow_stale_snapshot",
    "estimate_only",
    "include_derived",
    "include_trivial_kinds",
    "include_variants",
    "max_bytes",
    "max_cluster_size",
    "max_cycle_length",
    "max_emitted_edges",
    "max_results",
    "max_scan_items",
    "max_scored_pairs",
    "min_score",
    "skip_tests",
    "symbol_limit",
    "symbol_offset",
    "top_k_per_node",
];

/// The observe lens parameter blocks that share one base in the lean schema.
const OBSERVE_LENSES: &[&str] = &[
    "GotoParams",
    "ZoomParams",
    "ShowBodyParams",
    "ShowCallersParams",
    "FollowTrailParams",
];

/// The longest description that the lean schema keeps (the first sentence, cut at a word).
const LEAN_DESCRIPTION_CHARS: usize = 90;

/// The full schema of `tool` (`discover` or `observe`), as `tool_schema` sends it.
pub(super) fn full_input_schema(tool: &str) -> Option<Arc<JsonObject>> {
    match tool {
        "discover" => Some(rmcp::handler::server::common::schema_for_type::<
            DiscoverParams,
        >()),
        "observe" => Some(rmcp::handler::server::common::schema_for_type::<
            ObserveParams,
        >()),
        _ => None,
    }
}

/// The lean `tools/list` schema of `observe`.
pub(super) fn observe_list_schema() -> Arc<JsonObject> {
    static SCHEMA: OnceLock<Arc<JsonObject>> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            let full = full_input_schema("observe").expect("observe schema");
            Arc::new(lean_input_schema("observe", &full))
        })
        .clone()
}

/// The lean `tools/list` schema of `discover`.
pub(super) fn discover_list_schema() -> Arc<JsonObject> {
    static SCHEMA: OnceLock<Arc<JsonObject>> = OnceLock::new();
    SCHEMA
        .get_or_init(|| {
            let full = full_input_schema("discover").expect("discover schema");
            Arc::new(lean_input_schema("discover", &full))
        })
        .clone()
}

/// The lean form of the full schema `full` of `tool`: see the module documentation.
pub(super) fn lean_input_schema(tool: &str, full: &JsonObject) -> JsonObject {
    let tuning = match tool {
        "observe" => OBSERVE_TUNING,
        "discover" => DISCOVER_TUNING,
        _ => &[],
    };
    let mut schema = Value::Object(full.clone());
    visit_objects_mut(&mut schema, &mut |object| lean_object(object, tuning));
    if tool == "observe" {
        share_lens_base(&mut schema);
    }
    inline_single_use_string_enums(&mut schema);
    match schema {
        Value::Object(object) => object,
        _ => full.clone(),
    }
}

fn visit_objects_mut(value: &mut Value, visit: &mut impl FnMut(&mut Map<String, Value>)) {
    match value {
        Value::Array(items) => {
            for item in items {
                visit_objects_mut(item, visit);
            }
        }
        Value::Object(object) => {
            visit(object);
            for member in object.values_mut() {
                visit_objects_mut(member, visit);
            }
        }
        _ => {}
    }
}

fn lean_object(object: &mut Map<String, Value>, tuning: &[&str]) {
    for noise in ["$schema", "title", "nullable", "additionalProperties"] {
        object.remove(noise);
    }
    // Strip JSON-Schema `format` hints (strings like `"uint"`), not a `properties.format` schema.
    if object.get("format").is_some_and(Value::is_string) {
        object.remove("format");
    }
    if object.get("default").is_some_and(Value::is_null) {
        object.remove("default");
    }
    if object.get("minimum").and_then(Value::as_f64) == Some(0.0) {
        object.remove("minimum");
    }
    // `anyOf: [X, null]` (an optional reference) is `X`.
    if let Some(Value::Array(any_of)) = object.get("anyOf")
        && any_of.len() == 2
        && is_null_schema(&any_of[1])
        && let Value::Object(inner) = any_of[0].clone()
    {
        object.remove("anyOf");
        for (key, member) in inner {
            object.entry(key).or_insert(member);
        }
    }
    // `type: [T, "null"]` is `T`.
    if let Some(Value::Array(types)) = object.get("type") {
        let kept = types
            .iter()
            .filter(|kind| kind.as_str() != Some("null"))
            .cloned()
            .collect::<Vec<_>>();
        let lean = match kept.len() {
            1 => kept[0].clone(),
            _ => Value::Array(kept),
        };
        object.insert("type".to_owned(), lean);
    }
    if let Some(Value::String(description)) = object.get_mut("description") {
        *description = first_sentence(description);
    }
    if let Some(Value::Object(properties)) = object.get_mut("properties") {
        properties.retain(|name, _| !tuning.contains(&name.as_str()));
    }
    if let Some(Value::Array(required)) = object.get_mut("required") {
        required.retain(|name| !name.as_str().is_some_and(|name| tuning.contains(&name)));
    }
}

fn is_null_schema(value: &Value) -> bool {
    value.get("type").and_then(Value::as_str) == Some("null")
        || (value.get("const").is_some_and(Value::is_null) && value.as_object().is_some())
}

/// The first sentence of `text`, at most [`LEAN_DESCRIPTION_CHARS`] characters (cut at a word,
/// with `...`).
pub(super) fn first_sentence(text: &str) -> String {
    let text = text.trim();
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        if matches!(ch, '.' | ';' | ':' | '\n') {
            let next = text[index + ch.len_utf8()..].chars().next();
            if next.is_none_or(char::is_whitespace) {
                end = index + usize::from(ch == '.');
                break;
            }
        }
    }
    let sentence = text[..end].trim();
    if sentence.chars().count() <= LEAN_DESCRIPTION_CHARS {
        return sentence.to_owned();
    }
    let cut = sentence
        .char_indices()
        .nth(LEAN_DESCRIPTION_CHARS - 3)
        .map_or(sentence.len(), |(index, _)| index);
    let head = &sentence[..cut];
    let head = head.rsplit_once(' ').map_or(head, |(head, _)| head);
    format!("{}...", head.trim_end_matches([',', ';', ':']))
}

/// The observe lens blocks on one base: the members that the five blocks share, with the same
/// schema, go to `ObserveCommon`, and each block keeps its own members and `allOf` the base.
fn share_lens_base(schema: &mut Value) {
    let definitions_key = if schema.get("$defs").is_some() {
        "$defs"
    } else {
        "definitions"
    };
    let Some(Value::Object(definitions)) = schema.get_mut(definitions_key) else {
        return;
    };
    let blocks = OBSERVE_LENSES
        .iter()
        .filter_map(|lens| definitions.get(*lens)?.get("properties")?.as_object())
        .collect::<Vec<_>>();
    if blocks.len() != OBSERVE_LENSES.len() {
        return;
    }
    let shared = blocks[0]
        .iter()
        .filter(|(name, member)| blocks.iter().all(|block| block.get(*name) == Some(*member)))
        .map(|(name, member)| (name.clone(), member.clone()))
        .collect::<Map<_, _>>();
    if shared.is_empty() {
        return;
    }
    for lens in OBSERVE_LENSES {
        let Some(Value::Object(block)) = definitions.get_mut(*lens) else {
            continue;
        };
        if let Some(Value::Object(properties)) = block.get_mut("properties") {
            properties.retain(|name, _| !shared.contains_key(name));
        }
        block.insert(
            "allOf".to_owned(),
            json!([{ "$ref": format!("#/{definitions_key}/ObserveCommon") }]),
        );
    }
    definitions.insert(
        "ObserveCommon".to_owned(),
        json!({
            "description": "The options of every lens: the target, the preset, the role and coverage options.",
            "type": "object",
            "properties": shared,
        }),
    );
}

/// Inline every `$defs`/`definitions` entry that is a pure string enum referenced once, so
/// `tools/list` exposes compact `"enum": [...]` arrays directly on the property while keeping
/// shared enums (such as `CrateTargetKind`) deduplicated in `$defs`.
fn inline_single_use_string_enums(schema: &mut Value) {
    let definitions_key = if schema.get("$defs").is_some() {
        "$defs"
    } else if schema.get("definitions").is_some() {
        "definitions"
    } else {
        return;
    };
    let prefix = format!("#/{definitions_key}/");
    let mut ref_counts = BTreeMap::<String, usize>::new();
    visit_objects_mut(schema, &mut |object| {
        if let Some(name) = object
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix(&prefix))
        {
            *ref_counts.entry(name.to_owned()).or_default() += 1;
        }
    });

    let Some(definitions) = schema.get(definitions_key).and_then(Value::as_object) else {
        return;
    };
    let inlinable = definitions
        .iter()
        .filter(|(name, def)| ref_counts.get(name.as_str()) == Some(&1) && is_pure_string_enum(def))
        .filter_map(|(name, def)| Some((name.clone(), def.as_object()?.clone())))
        .collect::<BTreeMap<_, _>>();
    if inlinable.is_empty() {
        return;
    }

    visit_objects_mut(schema, &mut |object| {
        let target = object
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix(&prefix))
            .and_then(|name| inlinable.get(name));
        if let Some(def) = target {
            object.remove("$ref");
            for (key, member) in def {
                object.entry(key.clone()).or_insert_with(|| member.clone());
            }
        }
    });
    if let Some(Value::Object(definitions)) = schema.get_mut(definitions_key) {
        for name in inlinable.keys() {
            definitions.remove(name);
        }
    }
}

fn is_pure_string_enum(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    let has_string_type = object.get("type").and_then(Value::as_str) == Some("string");
    let has_string_enum = object
        .get("enum")
        .and_then(Value::as_array)
        .is_some_and(|items| !items.is_empty() && items.iter().all(Value::is_string));
    let only_simple_keys = object
        .keys()
        .all(|key| matches!(key.as_str(), "type" | "enum" | "description"));
    has_string_type && has_string_enum && only_simple_keys
}

/// The long guide of `tool`, as `tool_schema` sends it: the text that the `tools/list`
/// description gave before on-point slice 6b, and the documentation gaps it closes.
pub(super) fn guide(tool: &str) -> Option<&'static str> {
    match tool {
        "observe" => Some(OBSERVE_GUIDE),
        "discover" => Some(DISCOVER_GUIDE),
        _ => None,
    }
}

const OBSERVE_GUIDE: &str = "Canonical read-view inspection over the hypergraph snapshot. Pass top-level `workspace` and `request: {lens, params}` with lens in `goto|zoom|show_body|show_callers|follow_trail`. Presets: an omitted `detail` is the default view (10 neighbors per kind without sibling rows, 10 trail rows, 12 callers and 12 callees, 25 exports, the whole body, no map pane); `detail=overview` lists the same and cuts a body at 32 lines with a cursor to the rest; `inspect` and `debug` widen the lists and add sibling rows and the map pane; `debug` also adds the tools' internal accounting (typed call sites, call-coverage proof flags, gap explanations, zoom salience counters). Node ids come only with `ids` (`short`, `full`) or `debug: true`, never with a preset. A cut list says how to continue: `hint` (the option that lists more) or `next_step` (the paged request); a cursor keeps every filter and view option of its first page, so send it alone (`follow_trail` cursors use format `follow-trail-v3`; older `v1`/`v2` cursors fail with `cursor_stale` and a replay `fix` at offset 0). An initial page of `show_callers` takes `list` (callers when only `offset` or `limit` is sent) and `limit`; an unpaged cap (`callsite_limit`, or `trail_limit` for `follow_trail`) sent instead of `limit` sizes the page; call trees (`include_call_trees: true`) are never paged: with `list` alone the trees are answered, with `offset` or `limit` the request is refused; each of these readings is named by a `request_notice`. A value that is clamped or not applied gets a `request_notice` diagnostic; an unknown `caller_crate`, `depth: 0`, or a workspace path that does not exist (`workspace_not_found`) is refused. Targets: `qualified_name`, workspace-relative `{file, byte_start, byte_end}` or `{file, line_start, line_end}` (or all five; `line_end` defaults to `line_start`), or `node_id` (64-char hex or unique >=8-char prefix). The legacy root `directory` (top level, or `request.params.directory`) is still accepted in place of `workspace`; send `workspace`. Envelope v2 (`v: 2`, the short form of `rmc.canonical-envelope.v2`, one shape with discover; the response does not echo the tool): `status` is three facts, `answered`, `complete` (false: a `coverage_incomplete` diagnostic names the unproved capability; for `show_callers` the Calls coverage of the focus is `callgraph.semantic_coverage`; rows remain true, a list may miss items) and `exhaustive`; a node has `node_kind` and `item_kind`, a neighbour or trail row its `relation`, a location (`focus`, `loc`) its `scale`, all lower case (no `focus` is an item view; a zoom names its rule by an id, which `response_fields` explains); the location of a node (the focal node, a neighbour's `loc`, a pick candidate) is `file`, `line_start`, `line_end`, `byte_start`, `byte_end`; any other location (a call or trail site: `file` and `line_start`; a gap, a module's `declared_at`, the `body`) gives its file and lines and no byte span; either is a target as it is; a paged list is `page` (`list`, `offset` (left out when 0), `returned`, `total`, `has_more`, `next_offset`, `next_cursor`, `order_by`) and every other cut list `<list>_page` (also carrying `order_by`); an error's `data` has `kind`, `field`, and `fix` (a request that parses) when one is known. Coverage detail is opt-in: by default `coverage` and `callgraph.semantic_coverage` give concise `state` and `gap_count` summaries; `include_coverage=true` (or `detail=debug`; an explicit `include_coverage=false` wins over every preset) returns the whole coverage block, focal `semantic_facts`, and `callgraph.semantic_coverage.gaps` (parts left out for the read limit are named in `omitted`, with `truncated: true`). `show_body`, `show_callers`, and `follow_trail` omit `neighbors` and `neighbors_page` unless `neighbor_limit`, `include_siblings=true`, or `detail=inspect|debug` is set. `follow_trail` also omits `exports` and `exports_page` unless `exports_limit`, `include_exports=true`, or `detail=inspect|debug` is set. `goto` lists neighbours by kind, each kind with up to `neighbor_limit` rows (10 by default): the parent, the children (modules, then items), the proven trait-impl members of a type (`relation: trait_impl_member`, hand-written before macro-generated), the enum variants and the fields of a struct (in source order), the impls of a trait (`relation: implementor`), the re-exports, and (with `include_siblings=true` or `detail=inspect|debug`; an explicit `include_siblings=false` wins over every preset) the siblings (`neighbors_page.order_by`: `kind_then_declaration_or_name`, or `source_order` for a file focus; `neighbors_page.total` counts every eligible row). In `follow_trail`, consecutive `callers` steps climb outward hop by hop from the previous hop's callers (preserving converging/diamond edges, stopping cycles, setting `steps[].hop` for `hop >= 2`, attaching `site.callee`, and checking frontier call coverage); `importers` rows carry their proven `use` site (`site.file`, `site.line_start`, `site.use_path`) without echoing `binding.from_module`. `budget` never trims or shrinks the view: the finished response is checked against its own `token_cost` (the bytes of the result's text blocks as sent / 4), a larger response is refused with its size (`view_too_large`), and a budget of that size returns it. Lines are 1-based and given when the file matches the snapshot; a row made by a macro (a derived method) has `generated: true` and the macro call's file and span; an out-of-line module's are its own file, whole, with its `mod` line as `declared_at`. Auto-prepares missing/stale snapshots process-free: cold starts and standard Cargo plan changes (`Cargo.toml`, `Cargo.lock`, `build.rs`, targets, config, env) auto-plan statically while module edits refresh via the walker, rebuilding in the background (waiting up to 25 s, `RMC_AUTO_BUILD_TIMEOUT_SECS`); manual `rmc-input-capture` is needed only for opt-in host expansions/stdlib or refused edge configs. While rebuilding or blocked, the lens answers from the last snapshot with `stale_answer` (changed files, rebuild state, and one `capture` step with `plan_trigger` when a plan change blocks it; `allow_stale_snapshot=true` skips the wait), and the rebuild publishes when it finishes. `show_body` of a changed file is refused (`body_file_changed`). Output format (every tool): the JSON is indented with two spaces, and a body's source text is not a JSON string: it is a plain-text content block of its own after the JSON, one header line `// <file>:<first>-<last>` and then the lines as the file has them; `body.text_block` is its index in the result's `content`.";

const DISCOVER_GUIDE: &str = "Canonical target discovery over the hypergraph and BM25 indexes. A row made by a macro (a derived method) has `generated: true` and the macro call's file and lines. Pass top-level `workspace` and `request: {mode, params}` with mode in `workspace_overview|lookup|by_content|similar_to|cluster|by_signature|by_attribute|structural|structural_summary|list_contents`; the legacy root `directory` is still accepted in place of `workspace`. Choosing a search mode: use `by_content` `hybrid` to find the code that does X (default choice for plain-language queries; fuses BM25 text search and dual summary+body semantic search with RRF `k=10`); use `by_content` `semantic` to explore a topic by meaning (scores callables with dual summary+body vectors, reads 50 items by default and grows up to 500 for deep pages with `total_is_lower_bound`, and labels every row with `match.strength`: `strong`, `related`, or `weak`); use `similar_to` to find copies or look-alikes of one anchor item (compares callable bodies, defaults to the anchor's kind family—callable or type—with an advisory `default_applied` `request_notice` and `item_kind: \"any\"` to turn the filter off, ranks 50 neighbors by default growing up to 500 for deep pages or fixed by `max_results`, and labels every row with `match.strength`). Project jargon works with `hybrid` (or `text` when it shares a word with the code), not with `semantic` alone; exact code words work in any mode. `text` and `hybrid` read query syntax (`\"…\"` phrases, `-x`, `+x`, `field:`); a query the parser rejects (`a::b`, `x + y`, `limit: u32`) is read as its lowercase plain terms with a `query_read_as_plain_terms` notice, and a query with no letter or digit, or only excluded terms, is refused. Returns ranked candidates (every item/module candidate carries its one-line `signature` and `visibility` across all modes, including `exact_literal`, `cluster`, `by_attribute`, `structural`, `dead_pub_report`, and `list_contents`; feed into `observe` via `target`, `{qualified_name}`, `node_id`, or a row's location as it is: `file`, `line_start`, `line_end`, `byte_start`, `byte_end`; a location that is no node row, such as a gap, gives its file and lines only, and is a target as it is too). Envelope v2 (`v: 2`, the short form of `rmc.canonical-envelope.v2`, one shape with observe; the response does not echo the tool or the mode): a row has `item_kind` (or `node_kind` when it is no item) and `target_kind` (a Cargo target), lower case; the list is paged by `page` (`list` (left out when it is `candidates`; `rows` for structural_summary), `offset` (left out when 0), `limit` (left out when 50; mode defaults: 50 for workspace_overview/lookup/crate_metrics/forbidden_dependencies, 20 for by_content text/semantic/exact_literal, similar_to, by_signature, by_attribute, list_contents, crate_edges; 15 for by_content hybrid, cluster, structural; 12 for name_collisions; 10 for dead_pub_report), `returned`, `total`, `total_is_lower_bound`, `has_more`, `next_offset`, `next_cursor`, `order_by`): send the same request with top-level `cursor` for the next page (bound to the snapshot and the request); an error's `data` has `kind`, `field`, and `fix` (a request that parses) when one is known. Production code only by default (`include_tests`/`include_examples` opt in). Every option is applied or refused: an unknown `profile`, kind, or crate is refused with the accepted values or the crate names it can mean (crate names use `_`), and a value that is clamped, not applied, defaulted (`default_applied`), or a rule glob that matches no crate gets a `request_notice` diagnostic; a workspace path that does not exist is refused as `workspace_not_found`. `status` is three facts: `answered` (something was found: rows, a total past this page, or evaluated `structural_summary` verdicts/crate counts), `complete` (no declaration gap or audit uncertainty can change the answer; else `declarations_incomplete` or `audit_incomplete` says where) and `exhaustive` (no cap, refused or skipped scan, bounded window, missing index or estimate cut the list; else `work`, `cost_warning` or `partial_coverage` says why); `{answered: false, complete: true, exhaustive: true}` proves 0 findings/matches (`page.total == 0`, including clean `structural` scans), while an empty page past the end of a list is `answered: true` with its `page.total`. By default `declarations_incomplete` and `role_filter` are one line each, `summary.coverage` is one line (`state`, `gap_count`), and a full scan sends no `work` report; top-level `include_coverage=true` restores the gap samples, the crate lists, and the whole coverage block. The source scans of `structural` read the snapshot's persisted sources with `syn`; their time is `timings.syntax_audit_ms`. `dead_pub` follows type references through the used API, and `summary.mode_metadata.consumer_filter` says which code counts as a consumer. `embedding_profile` takes a local built-in (`local-cpu-small`, `local-gpu-small`, `local-qwen3-4b`, `local-qwen3-8b`) or host profile (`--embedding-profiles`, `RMC_EMBEDDING_PROFILES`, `~/.config/rust-code-mcp/embedding_profiles.toml`; a workspace `embedding_profiles.toml` is not read); a similarity answer names the profile in `summary.mode_metadata.embedding_profile`, `vectors: cached_only` when only cached item vectors were read, and `query_vector` (`embedded` or `cached`) when a query vector was used (query vectors are cached per profile, model version, and text in the artifact root). Auto-prepares missing/stale hypergraph snapshots process-free: cold starts and standard Cargo plan changes (`Cargo.toml`, `Cargo.lock`, `build.rs`, targets, config, env) auto-plan statically while module edits refresh via the walker, rebuilding in the background (waiting up to 25 s, `RMC_AUTO_BUILD_TIMEOUT_SECS`); manual `rmc-input-capture` is needed only for opt-in host expansions/stdlib or refused edge configs. If not done in time or blocked, graph modes answer from the last snapshot with a concise `stale_answer` diagnostic (up to 10 `changed_files` with counts, `rebuild` state, and one `capture` step with `plan_trigger`/up to 10 `new_files` when blocked; `allow_stale_snapshot=true` skips the wait), semantic modes refuse it (`stale_snapshot`), and the rebuild publishes when it finishes, carrying item vectors over with no provider call; a setup refusal (all three facts false) names the step that works as its diagnostic's `fix` (with `embed_items` and `embedding_profile` for semantic modes). It also auto-refreshes BM25 on text/hybrid `by_content` (hybrid degrades to fresh BM25 with `exhaustive: false` if graph is stale/unconfigured; fallback rows still emit envelope-v2 rows—unchanged files resolve to stale-snapshot nodes for `observe`, while changed/new files or missing snapshots synthesize v2 rows with `details.resolved: false`—and apply the role filter via stale snapshot roles, package path rules, or unknown), and auto-embeds <=256 missing items for unmetered local/loopback profiles (metered remote profiles like OpenRouter use `CachedOnly` for items—never embedding missing items—while semantic/hybrid `by_content` still embeds a new search query when cached item vectors exist).";

/// What each response field of `tool` means (on-point slice 6b, defect `0a 15-1`): field paths
/// of envelope v2 and their meaning.
pub(super) fn response_fields(tool: &str) -> Option<Value> {
    let common = json!({
        "v": "2: the envelope version, rmc.canonical-envelope.v2. The response does not echo the tool or the discover mode: they are the request's",
        "status.answered": "there is an answer: rows, a total past this page, an aggregate, or a view; {answered: false, complete: true, exhaustive: true} proves 0 findings/matches (page.total == 0; clean structural scans)",
        "status.complete": "no known gap (an unproved declaration, an audit uncertainty, an unproved capability) can change the answer",
        "status.exhaustive": "no cap, refused or skipped scan, bounded window, missing index or estimate cut the list; a page with has_more is exhaustive",
        "page": "the paged list: list (left out when it is candidates, the rows of data.candidates), offset (left out when 0), limit (discover; left out when 50; mode defaults: 50 standard, 20 dense/crate_edges, 15 hybrid/cluster/structural, 12 name_collisions, 10 dead_pub_report), returned, total, total_is_lower_bound (only when true), has_more, next_offset and next_cursor (only with has_more), order_by (deterministic sort order of the list)",
        "<list>_page": "a cut list that is not the paged one: returned, total, has_more, offset (left out when 0), order_by (deterministic sort order of the list), and hint (the option that lists more) or next_step (the paged request)",
        "file, line_start, line_end, byte_start, byte_end": "a location: workspace-relative file, 1-based inclusive lines (when the file matches the snapshot), half-open byte span; a valid target as it is. Only a node row has the byte span (a row, a focal node, a neighbour's loc, a pick candidate, a cluster pair); any other location (a call or trail site, a gap, a module's declared_at, a body, a fact's origin) gives its file and lines only, once they are known",
        "generated": "true for a row that a macro made; its location is the macro call",
        "qualified_name": "the name of a node; a node in a role is an object under the role (caller, callee, consumer, producer, enclosing_function, representative, ...)",
        "node_kind": "workspace, crate, module, item, external_symbol, file; left out on any object that has an item_kind (it is an item)",
        "item_kind": "function, method, assoc_function, struct, enum, enum_variant, union, trait, type_alias, foreign_type, const, static, assoc_const, assoc_type, macro_def",
        "target_kind": "a Cargo target kind: lib, bin, example, test, bench, build, unknown",
        "visibility": "the source keyword: pub, pub(crate), pub(super), pub(in crate::path), private, or inherited (a member of a trait impl)",
        "signature": "the declaration header as the source writes it, on one line",
        "diagnostics[].kind": "role_filter (rows the role filter hid: hidden, by_role, unit), declarations_incomplete (gap_count, scope, state), coverage_incomplete, partial_coverage, cost_warning (reason, cap {name, value, kept, matched}, actions), request_notice (clamped, not_applied, never_matches, default_applied, query_read_as_plain_terms), stale_answer (changed_files up to 10 with counts, rebuild state, capture), lookup_miss (next_step), not_scanned, a setup refusal (field workspace, fix)",
        "token_cost": "the bytes of the result's text blocks as sent / 4, rounded up: what budget is checked against",
        "content[]": "the result's text blocks: content[0] is this JSON, indented with two spaces; a source text or path list (a body's text, a workspace read's content, a workspace files path list, a list_contents outline) is a plain-text block of its own after it; the JSON names that block by its index in content (text_block, content_block, paths_block, outline_block)",
        "error.data": "kind (the mistake), field (the request path), value, accepted, candidates, fix (a request that parses), example",
    });
    let specific = match tool {
        "discover" => json!({
            "data.candidates[]": "the rows: qualified_name, item_kind or node_kind, target_kind, file, lines, bytes, visibility, signature, and what the mode adds",
            "data.outline_block": "list_contents(format=\"outline\"): content block index of the body-stripped Rust AST outline; summary.mode_metadata gives format, files_included, files_total, truncated, parse_fallbacks",
            "data.candidates[].doc": "lookup, similar_to, by_content (text, semantic, hybrid): the first doc line (not with summary: true)",
            "data.candidates[].module_file": "a module row: the module's own file (the row's file is its mod line)",
            "data.candidates[].match": "score (raw_score when it differs, fused_from for a fused hybrid match), strength (by_content semantic and similar_to only; see data.candidates[].match.strength); source only when the rows differ in it. The score kind follows from the mode: lookup relevance (1.0 for an exact name, not sent), by_content relevance (bm25) or similarity (semantic), similar_to and cluster similarity, the scans boolean (not sent). A row's rank is page.offset (0 when left out) + its index + 1",
            "data.candidates[].match.strength": "strong | related | weak, on by_content(semantic) and similar_to rows alongside raw score (computed over the full ranked list before paging, so page 2 matches limit=10). similar_to bands by embedding profile (code-to-code cosine): calibrated overlap_thresholds (e.g., Voyage: strong >= 0.93, related 0.88..0.93, weak < 0.88); local-cpu-small (BGE): strong >= 0.80, related 0.75..0.80, weak < 0.75; default / local Qwen3 & uncalibrated profiles (local-gpu-small, local-qwen3-4b, local-qwen3-8b): strong >= 0.85, related 0.80..0.85, weak < 0.80. by_content(semantic) uses query-relative bands (query-to-code cosines shift by query, so fixed bands overlap) with top1 = rank-1 score and rank10 = rank-10 score (or 0 if fewer than 10 hits): strong when score >= 0.05, score >= 0.85 * top1, and rank10 <= 0.70 * top1 (clear peak); related when score >= 0.03 and score >= 0.50 * top1; weak otherwise",
            "data.candidates[].preview": "by_content exact_literal: the matched line, one line, cut to a window (… marks a cut). Other by_content (text, semantic, hybrid) and similar_to rows give signature and doc instead",
            "data.candidates[].details": "what the mode adds: centrality and the crate metrics (workspace_overview), cluster_id and the pair partner other (cluster), the matched attribute (by_attribute), the audit facts (structural; context of function_body_pattern: the matched source lines, one string per line), via (lookup through re-exports), resolved: false (synthesized BM25 fallback row on a changed/new file or missing snapshot); role only when it is not production",
            "data.summary.coverage": "one line: state, gap_count. With include_coverage: rows, rows_read, row_claim_gaps (distinct gaps of the row claims), snapshot (a short graph fingerprint), unavailable (capabilities with no fact), truncated_rows and truncated_rows_count (rows whose facts were cut), and the state blocks",
            "data.candidates[].semantic_facts": "include_coverage only: the row's own coverage claims with their gaps (file and lines; candidate_count only when the gap has candidates; see_row: the row that gave the claim), origins, omitted (parts left out for the read limit). The claims of the row's whole file are counted in data.summary.coverage.source_file; the per-claim census and the file-wide claims are internal accounting",
            "data.summary.mode_metadata": "the facts of the mode: embedding_profile, vectors: cached_only, query_vector (embedded or cached), and strength_bands (active scale and strong_min/related_min cutoffs for similar_to and by_content semantic; query_relative_cosine also reports top1, rank10, and clear_peak) (similarity), best_below_threshold, semantic_below_floor, total_bound, removed_by_filter, consumer_filter, patterns_used, edge_rule",
            "data.summary.structural_aggregate.rows": "the aggregate of structural_summary: crate_metrics (metrics: afferent, efferent, instability, abstractness, item_count), crate_edges (default limit 20; consumer, producer, direct_cargo_dep (direct Cargo.toml dep vs transitive facade), unique_symbols, refs; symbols with include_symbols, plus symbols_page with order_by refs_desc_then_qualified_name when sliced), name_collisions (default limit 12; findings; both cross_crate_type_collision and within_crate_type_duplicate locations give file, lines, byte span, and item_kind unless summary=true), dead_pub_report (crates with finding_count; findings are candidates with default limit 10, omitted when summary=true), forbidden_dependencies (rules: one verdict for each rule with its patterns; edges_checked: direct, so a dependency through another crate is no violation; violations)",
            "data.summary.workspace_overview.graph_stats_all_compilations": "counts over every compilation of the snapshot, the cfg(test) copies of the crates included",
            "data.work": "a scan that was refused, capped, skipped, partial or estimated: scan, reason, the caps and the counts",
            "data.readiness": "the index states when the answer depends on them",
            "timings": "total_ms, and syntax_audit_ms for a source scan",
        }),
        "observe" => json!({
            "focus.scale": "the location kind of the view: workspace, crate, module, item, body, file, external_symbol. No focus is the default, an item view (scale: item)",
            "data.focal_node": "the node of the view: qualified_name, item_kind (or node_kind when it is no item), file, lines, bytes, visibility, signature, attributes (the doc comment and attributes, on goto and zoom; show_body's body holds them), display_name (only when it is not the last segment), declared_at (an out-of-line module's mod line: file and lines)",
            "data.coverage": "one line: state, gap_count; the whole block with include_coverage (see discover data.summary.coverage)",
            "data.neighbors[]": "qualified_name, relation (parent, child, trait_impl_member, enum_variant, field, implementor, reexport, sibling [opt-in via include_siblings=true or detail=inspect|debug], import, file_item), item_kind, loc (scale, and file and lines for a field, an implementor or a file item); neighbors_page counts eligible rows and sets order_by to kind_then_declaration_or_name (or source_order for a file focus)",
            "data.exports[]": "a binding of the module: qualified_name of its target, binding_kind (declared, named_import, glob_import, extern_crate_import), item_kind of an item target (node_kind of a module or external target), visibility as the source spells it when it is not pub; visible_name only for a rename",
            "data.callgraph.callers[] / callees[]": "a call site: the other end (caller or callee: qualified_name, target_kind, target_kinds of every copy, the cfg(test) one included), file and line_start; reference_kind when it is not a direct call. With include_references=true, callers also surfaces incoming non-call references (falling back to the enclosing item or module when outside a modeled function)",
            "data.callgraph.semantic_coverage": "the Calls coverage of the focus: state and gap_count by default; with include_coverage=true or detail=debug also gaps (reason, file, lines, candidate_count only when the gap has candidates, relation: in_focus or possible_caller; enclosing_function names a callable holding a possible_caller gap, or enclosing_item for a non-callable item such as a derived struct) and gaps_page when capped. The proof flags only with detail=debug",
            "data.callgraph.callers_tree / callees_tree": "include_call_trees: the call tree to depth; a node gives qualified_name (crate_name only when the name does not start with it), its callers or callees (none on a node that has none), truncated_at_cycle and truncated_at_depth when the branch is cut",
            "data.callgraph.typed_calls": "detail=debug only: the typed call sites behind the rows",
            "data.body": "file and lines of the returned part (bytes only when the file has no checked line table) and text_block: the index in content of the plain-text block that holds the text (a `// <file>:<first>-<last>` header line, then the lines as the file has them; an empty text stays here as text); whole (the lines of the whole body) and lines_page when the text is a part. A trail's attached body is the same",
            "data.pick": "zoom in: rule (the id of the rule that picked the view, see data.pick.rule), candidates (qualified_name, item_kind or loc.scale, uses: the distinct functions that call or refer to it; salience with kind_rank and size_bytes only with detail=debug), candidates_page",
            "data.pick.rule": rmc_tools_observe::observe::zoom_rule_guide(),
            "data.steps[]": "follow_trail: each view, with lens, kind or depth, hop (1-based hop number on climbed consecutive callers steps when hop >= 2), scale, qualified_name, complete, result, result_count, result_at (response, step or count_only) and rule (zoom_in: the rule's id, see data.pick.rule)",
            "data.trail[]": "the rows of a follow_trail step: qualified_name, relation, item_kind, site (file and line_start of the call, use directive, or reference; climbed callers rows at hop >= 2 include site.callee), binding (importer rows omit redundant from_module), dependency (symbols/imports capped by detail: overview 5 symbols + 0 imports [5 if symbols empty], inspect 15/15, debug all; imports omit redundant from_module; cut lists emit symbols_page/imports_page with order_by), usage_summary",
            "data.map_pane": "key (send it back as known_map_pane_key), reused, scope (crates with role-filtered afferent and efferent matching include_tests/include_examples, modules with depth and child_count, clusters, target_kinds, crates_hidden_by_target_kind, crates_over_cap)",
        }),
        _ => return None,
    };
    let (Value::Object(mut fields), Value::Object(specific)) = (common, specific) else {
        return None;
    };
    fields.extend(specific);
    Some(Value::Object(fields))
}

#[cfg(test)]
#[path = "../tests/router_schema_tests.rs"]
mod tests;
