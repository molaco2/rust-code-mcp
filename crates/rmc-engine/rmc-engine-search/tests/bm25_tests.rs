use super::*;
use rmc_engine_chunker::{ChunkContext, CodeChunk};
use std::path::PathBuf;
use tantivy::doc;

fn in_memory_search() -> Bm25Search {
    let schema = ChunkSchema::new();
    Bm25Search::from_index(Index::create_in_ram(schema.schema())).unwrap()
}

fn create_test_chunk(id: ChunkId, name: &str, content: &str) -> CodeChunk {
    CodeChunk {
        id,
        content: content.to_string(),
        context: ChunkContext {
            file_path: PathBuf::from("test.rs"),
            module_path: vec!["crate".to_string()],
            symbol_name: name.to_string(),
            symbol_kind: "function".to_string(),
            docstring: Some(format!("Test function {}", name)),
            attributes: vec![],
            imports: vec![],
            outgoing_calls: vec![],
            semantic_node_id: None,
            context_source: rmc_engine_chunker::ChunkContextSource::SyntaxOnly,
            parent_symbol_name: None,
            split_part: None,
            split_total: None,
            line_start: 1,
            line_end: 5,
        },
        overlap_prev: None,
        overlap_next: None,
    }
}

#[test]
fn test_bm25_search_creation() {
    let _ = in_memory_search();
}

#[test]
fn test_bm25_index_and_search() {
    let bm25_search = in_memory_search();

    // Create test chunks
    let chunk1_id = ChunkId::new();
    let chunk1 = create_test_chunk(
        chunk1_id,
        "parse_file",
        "fn parse_file(path: &Path) -> Result<String> { }",
    );

    let chunk2_id = ChunkId::new();
    let chunk2 = create_test_chunk(
        chunk2_id,
        "read_content",
        "fn read_content(file: &str) -> String { }",
    );

    // Index chunks
    let mut index_writer = bm25_search.index().writer(50_000_000).unwrap();
    let schema = bm25_search.schema();

    // Add chunk1
    let chunk1_json = serde_json::to_string(&chunk1).unwrap();
    index_writer
        .add_document(doc!(
            schema.chunk_id => chunk1_id.to_string(),
            schema.content => chunk1.content.clone(),
            schema.symbol_name => chunk1.context.symbol_name.clone(),
            schema.symbol_kind => chunk1.context.symbol_kind.clone(),
            schema.file_path => chunk1.context.file_path.display().to_string(),
            schema.module_path => chunk1.context.module_path.join("::"),
            schema.docstring => chunk1.context.docstring.clone().unwrap_or_default(),
            schema.chunk_json => chunk1_json,
        ))
        .unwrap();

    // Add chunk2
    let chunk2_json = serde_json::to_string(&chunk2).unwrap();
    index_writer
        .add_document(doc!(
            schema.chunk_id => chunk2_id.to_string(),
            schema.content => chunk2.content.clone(),
            schema.symbol_name => chunk2.context.symbol_name.clone(),
            schema.symbol_kind => chunk2.context.symbol_kind.clone(),
            schema.file_path => chunk2.context.file_path.display().to_string(),
            schema.module_path => chunk2.context.module_path.join("::"),
            schema.docstring => chunk2.context.docstring.clone().unwrap_or_default(),
            schema.chunk_json => chunk2_json,
        ))
        .unwrap();

    index_writer.commit().unwrap();

    // Search for "parse"
    let mut bm25_search_mut = bm25_search.clone();
    bm25_search_mut.reload().unwrap();

    let results = bm25_search_mut.search("parse", 10).unwrap();

    // Should find chunk1 (parse_file)
    assert!(!results.is_empty());
    assert_eq!(results[0].0, chunk1_id);
    assert_eq!(results[0].2.context.symbol_name, "parse_file");
}

#[test]
fn test_bm25_search_multiple_fields() {
    let bm25_search = in_memory_search();

    // Create chunk with "error" in docstring
    let chunk_id = ChunkId::new();
    let mut chunk = create_test_chunk(chunk_id, "handle_result", "fn handle_result() { }");
    chunk.context.docstring = Some("Handles error cases".to_string());

    // Index it
    let mut index_writer = bm25_search.index().writer(50_000_000).unwrap();
    let schema = bm25_search.schema();

    let chunk_json = serde_json::to_string(&chunk).unwrap();
    index_writer
        .add_document(doc!(
            schema.chunk_id => chunk_id.to_string(),
            schema.content => chunk.content.clone(),
            schema.symbol_name => chunk.context.symbol_name.clone(),
            schema.symbol_kind => chunk.context.symbol_kind.clone(),
            schema.file_path => chunk.context.file_path.display().to_string(),
            schema.module_path => chunk.context.module_path.join("::"),
            schema.docstring => chunk.context.docstring.clone().unwrap(),
            schema.chunk_json => chunk_json,
        ))
        .unwrap();

    index_writer.commit().unwrap();

    // Search for "error" (in docstring, not in content or symbol name)
    let mut bm25_search_mut = bm25_search.clone();
    bm25_search_mut.reload().unwrap();

    let results = bm25_search_mut.search("error", 10).unwrap();

    // Should find the chunk via docstring match
    assert!(!results.is_empty());
    assert_eq!(results[0].0, chunk_id);
}

fn index_chunk(search: &Bm25Search, chunk: &CodeChunk) {
    let mut index_writer = search.index().writer(50_000_000).unwrap();
    let schema = search.schema();
    let chunk_json = serde_json::to_string(chunk).unwrap();
    index_writer
        .add_document(doc!(
            schema.chunk_id => chunk.id.to_string(),
            schema.content => chunk.content.clone(),
            schema.symbol_name => chunk.context.symbol_name.clone(),
            schema.symbol_kind => chunk.context.symbol_kind.clone(),
            schema.file_path => chunk.context.file_path.display().to_string(),
            schema.module_path => chunk.context.module_path.join("::"),
            schema.docstring => chunk.context.docstring.clone().unwrap_or_default(),
            schema.chunk_json => chunk_json,
        ))
        .unwrap();
    index_writer.commit().unwrap();
}

/// Frozen-style fixture: production symbol name match outranks a helper
/// whose body restates the same tokens. Both retrieval fields remain
/// searchable; boost only changes relative rank.
#[test]
fn symbol_name_boost_ranks_named_anchor_above_body_only_helper() {
    let bm25_search = in_memory_search();

    let anchor_id = ChunkId::new();
    let mut anchor = create_test_chunk(
        anchor_id,
        "build_and_persist",
        "fn build_and_persist(workspace: &Ws, store: &Store) -> Result<BuildResult> { plan(); seal(); }",
    );
    anchor.context.docstring =
        Some("Persist a sealed hypergraph snapshot after workspace build".into());
    anchor.context.file_path = PathBuf::from("crates/rmc-graph-build/src/build.rs");

    let helper_id = ChunkId::new();
    let mut helper = create_test_chunk(
        helper_id,
        "fixture_persist_helper",
        // Body deliberately repeats the NL query tokens without matching the symbol.
        "fn fixture_persist_helper() { \
             // persist sealed hypergraph snapshot after workspace build \
             // persist sealed hypergraph snapshot after workspace build \
             let _ = build_fixture(); }",
    );
    helper.context.docstring = Some("Test helper for graph fixtures".into());
    helper.context.file_path = PathBuf::from("crates/rmc-graph-build/tests/helpers.rs");

    index_chunk(&bm25_search, &anchor);
    index_chunk(&bm25_search, &helper);

    let mut search = bm25_search;
    search.reload().unwrap();

    // Natural-language frozen query from the three-way comparison.
    let results = search
        .search(
            "persist sealed hypergraph snapshot after workspace build",
            10,
        )
        .unwrap();
    assert!(
        results.len() >= 2,
        "both production and helper legs must surface: {results:?}"
    );
    let names: Vec<&str> = results
        .iter()
        .map(|(_, _, c)| c.context.symbol_name.as_str())
        .collect();
    assert!(
        names.contains(&"build_and_persist"),
        "anchor present: {names:?}"
    );
    assert!(
        names.contains(&"fixture_persist_helper"),
        "helper leg not hidden: {names:?}"
    );
    assert_eq!(
        results[0].2.context.symbol_name, "build_and_persist",
        "symbol/doc boosts should rank the named production anchor first; got {names:?}"
    );
}

/// Docstring-only match must still retrieve, and beat a longer body that
/// only echoes the same terms under equal default field weights would not
/// reliably prefer docs without the boost.
#[test]
fn docstring_boost_prefers_documented_api_over_long_body_echo() {
    let bm25_search = in_memory_search();

    let api_id = ChunkId::new();
    let mut api = create_test_chunk(
        api_id,
        "open_current",
        "fn open_current(store: &GraphStore) -> Result<Option<OpenedSnapshot>> { Ok(None) }",
    );
    api.context.docstring = Some("Open the current sealed snapshot for read-only reuse".into());

    let echo_id = ChunkId::new();
    let mut echo = create_test_chunk(
        echo_id,
        "test_open_path_echo",
        "fn test_open_path_echo() { \
             // open current sealed snapshot for read only reuse \
             // open current sealed snapshot for read only reuse \
             // open current sealed snapshot for read only reuse \
             assert!(true); }",
    );
    echo.context.docstring = Some("echo path".into());

    index_chunk(&bm25_search, &api);
    index_chunk(&bm25_search, &echo);

    let mut search = bm25_search;
    search.reload().unwrap();

    let results = search
        .search("open current sealed snapshot read-only reuse", 10)
        .unwrap();
    assert!(results.len() >= 2, "both legs present: {results:?}");
    assert_eq!(results[0].2.context.symbol_name, "open_current");
    assert!(
        results
            .iter()
            .any(|(_, _, c)| c.context.symbol_name == "test_open_path_echo"),
        "body-only echo must remain retrievable"
    );
}

#[test]
fn query_stop_words_drop_whole_function_words_only() {
    assert_eq!(
        query_without_stop_words("split a key value pair from a settings file"),
        "split key value pair settings file"
    );
    // A word inside an identifier stays; so does a query with parser syntax.
    assert_eq!(query_without_stop_words("call to_string"), "call to_string");
    assert_eq!(
        query_without_stop_words("\"a key\" for the file"),
        "\"a key\" for the file"
    );
    assert_eq!(
        query_without_stop_words("symbol_name:for"),
        "symbol_name:for"
    );
    // A query of stop words only is kept as given.
    assert_eq!(query_without_stop_words("for"), "for");
    assert_eq!(query_without_stop_words("in the"), "in the");
    assert_eq!(
        query_without_stop_words("parse_config_line"),
        "parse_config_line"
    );
}

/// The smoke fixture: "a" and "from" matched the doc comments "Make a full
/// bucket" and "a byte slice", and so outranked the one item that the query
/// describes.
#[test]
fn stop_words_do_not_rank_unrelated_doc_comments_first() {
    let bm25_search = in_memory_search();
    for (name, doc, body) in [
        (
            "new",
            "Make a full bucket.",
            "pub fn new(capacity: u32) -> Self { Self { capacity, tokens: capacity } }",
        ),
        (
            "adler32_checksum",
            "Compute the Adler-32 checksum of a byte slice.",
            "pub fn adler32_checksum(data: &[u8]) -> u32 { let mut a: u32 = 1; a }",
        ),
        (
            "parse_config_line",
            "Parse one `key=value` line of a configuration file.",
            "pub fn parse_config_line(line: &str) -> Option<(String, String)> { \
             let (key, value) = line.split_once('=')?; None }",
        ),
    ] {
        let mut chunk = create_test_chunk(ChunkId::new(), name, body);
        chunk.context.docstring = Some(doc.into());
        index_chunk(&bm25_search, &chunk);
    }
    let mut search = bm25_search;
    search.reload().unwrap();

    let results = search
        .search("split a key value pair from a settings file", 10)
        .unwrap();
    let names: Vec<&str> = results
        .iter()
        .map(|(_, _, chunk)| chunk.context.symbol_name.as_str())
        .collect();
    assert_eq!(names.first(), Some(&"parse_config_line"), "{names:?}");
    assert!(!names.contains(&"new"), "only 'a' matched it: {names:?}");
}

/// G11: the plain-terms reading is decided from the text alone. Each row is a query that the
/// strict parser rejects (or reads with no term) and what BM25 makes of it.
#[test]
fn plain_query_rewrites_or_refuses() {
    for (query, expected) in [
        ("services::history", "services history"),
        ("history + limit", "history limit"),
        ("limit: u32", "limit u32"),
        ("fn history(params", "fn history params"),
        ("\"history limit", "history limit"),
        ("#[derive(Debug)] history", "derive debug history"),
        ("history NOT", "history"),
        ("history -test", "history -test"),
        ("RunWith AND Origin", "runwith origin"),
        ("find the limit", "find limit"),
    ] {
        assert_eq!(plain_query(query).unwrap(), expected, "query {query:?}");
    }
    for query in ["->", "::", "AND", "*", " !, "] {
        assert!(
            matches!(plain_query(query), Err(SearchError::NoSearchTerms)),
            "query {query:?} has no term"
        );
    }
    for query in ["-limit", "NOT limit", "-a -b"] {
        assert!(
            matches!(plain_query(query), Err(SearchError::OnlyExclusions)),
            "query {query:?} only excludes"
        );
    }
}

/// G11: a query that the strict parser rejects is read as its plain terms and finds its rows;
/// a query that parses keeps its meaning, exclusions included; a termless query is refused.
#[test]
fn strict_failures_read_as_plain_terms_and_find_rows() {
    let bm25_search = in_memory_search();
    for (name, body) in [
        (
            "history",
            "fn history(params: &Value) -> u32 { read.limit.min(HISTORY_LIMIT) }",
        ),
        ("test_history", "fn test_history() { history(); }"),
    ] {
        let mut chunk = create_test_chunk(ChunkId::new(), name, body);
        chunk.context.docstring = None;
        index_chunk(&bm25_search, &chunk);
    }
    let mut search = bm25_search;
    search.reload().unwrap();
    let names = |query: &str| -> Vec<String> {
        let rows = search.search(query, 10).unwrap();
        rows.into_iter()
            .map(|(_, _, chunk)| chunk.context.symbol_name)
            .collect()
    };
    for query in [
        "services::history",
        "history + limit",
        "limit: u32",
        "fn history(params",
    ] {
        assert!(
            matches!(search.query_reading(query), Ok(QueryReading::PlainTerms(_))),
            "query {query:?}"
        );
        assert!(
            names(query).contains(&"history".to_string()),
            "query {query:?}"
        );
    }
    assert_eq!(
        search.query_reading("content:history").unwrap(),
        QueryReading::AsWritten
    );
    assert_eq!(names("history -test"), vec!["history".to_string()]);
    assert!(matches!(
        search.query_reading("->"),
        Err(SearchError::NoSearchTerms)
    ));
    assert!(
        search.search("->", 10).is_err(),
        "a termless query is refused, not empty"
    );
}
