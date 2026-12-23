//! BM25 (lexical) search for code chunks using Tantivy
//!
//! Provides chunk-level BM25 search to complement vector search in hybrid scenarios.

use crate::error::SearchError;
use crate::schema::ChunkSchema;
use rmc_engine_chunker::{ChunkId, CodeChunk};
use tantivy::collector::TopDocs;
use tantivy::query::{Query, QueryParser};
use tantivy::schema::Value;
use tantivy::{Index, IndexReader, TantivyDocument};

/// Default boost for `symbol_name` relative to body `content` (weight 1.0).
///
/// Chosen so exact/near-exact symbol matches outrank long body hits that only
/// mention the same tokens incidentally. See
/// `.plans/production-readiness/reports/search-ranking-frozen-corpus.md`.
pub const SYMBOL_NAME_FIELD_BOOST: f32 = 2.5;

/// Default boost for `docstring` relative to body `content` (weight 1.0).
///
/// Docstrings are short intent text; boosting them favors documented production
/// APIs over test helpers that restate the same words in bodies.
pub const DOCSTRING_FIELD_BOOST: f32 = 2.0;

/// English function words that a natural-language query carries but that do
/// not identify code. Each one matches many unrelated doc comments ("a byte
/// slice", "Make a full bucket"), so it adds score to unrelated chunks.
pub const QUERY_STOP_WORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "by", "for", "from", "in", "into", "is", "it",
    "its", "of", "on", "or", "that", "the", "this", "to", "was", "with",
];

/// Drop the stop words of a plain query before it is parsed. Only whole
/// words go: a word inside an identifier (`to_string`) stays. A query with
/// parser syntax (`"`, `:`) and a query of stop words only are kept as given.
/// The index and its tokenizer are unchanged, so no reindex is needed.
pub fn query_without_stop_words(query: &str) -> std::borrow::Cow<'_, str> {
    if query.contains(['"', ':']) {
        return std::borrow::Cow::Borrowed(query);
    }
    let is_stop = |word: &str| {
        let bare = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
        QUERY_STOP_WORDS.contains(&bare.to_lowercase().as_str())
    };
    let words: Vec<&str> = query.split_whitespace().collect();
    if words.iter().all(|word| is_stop(word)) || !words.iter().any(|word| is_stop(word)) {
        return std::borrow::Cow::Borrowed(query);
    }
    std::borrow::Cow::Owned(
        words
            .into_iter()
            .filter(|word| !is_stop(word))
            .collect::<Vec<_>>()
            .join(" "),
    )
}

/// How BM25 read a query: as written, or as the plain terms of [`plain_query`] because the
/// strict query parser rejected the text (`a::b`, `x + y`, `limit: u32`, a bare `NOT`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueryReading {
    /// The strict query parser accepted the query.
    AsWritten,
    /// The strict parser rejected the query; BM25 read these plain terms instead.
    PlainTerms(String),
}

/// The plain-terms reading of a query, decided from its text alone (no index).
///
/// Each word is split on every non-alphanumeric character, as the `default` tokenizer splits,
/// and lowercased, so no term can be a grammar keyword or a field. `NOT x` and `-x` exclude `x`,
/// `+x` requires it, and a bare `AND`, `OR` or `IN` is dropped. Included stop words are dropped
/// unless every included term is one. A query with no term is refused with
/// [`SearchError::NoSearchTerms`]; one whose terms are all excluded with
/// [`SearchError::OnlyExclusions`].
pub fn plain_query(query: &str) -> Result<String, SearchError> {
    let mut terms: Vec<(&'static str, String)> = Vec::new();
    let mut exclude_next = false;
    for word in query.split_whitespace() {
        match word {
            "AND" | "OR" | "IN" => continue,
            "NOT" => {
                exclude_next = true;
                continue;
            }
            _ => {}
        }
        let (sign, rest) = if let Some(rest) = word.strip_prefix('-') {
            ("-", rest)
        } else if let Some(rest) = word.strip_prefix('+') {
            ("+", rest)
        } else {
            ("", word)
        };
        let sign = if std::mem::take(&mut exclude_next) {
            "-"
        } else {
            sign
        };
        terms.extend(
            rest.split(|c: char| !c.is_alphanumeric())
                .filter(|term| !term.is_empty())
                .map(|term| (sign, term.to_lowercase())),
        );
    }
    if terms.is_empty() {
        return Err(SearchError::NoSearchTerms);
    }
    if terms.iter().all(|(sign, _)| *sign == "-") {
        return Err(SearchError::OnlyExclusions);
    }
    let is_stop = |(sign, term): &(&str, String)| {
        sign.is_empty() && QUERY_STOP_WORDS.contains(&term.as_str())
    };
    let keep_stop_words = terms
        .iter()
        .filter(|(sign, _)| sign.is_empty())
        .all(is_stop);
    Ok(terms
        .iter()
        .filter(|term| keep_stop_words || !is_stop(term))
        .map(|(sign, term)| format!("{sign}{term}"))
        .collect::<Vec<_>>()
        .join(" "))
}

/// BM25 search for code chunks
///
/// This wraps a Tantivy index configured with ChunkSchema, providing
/// chunk-level lexical search that can be merged with vector search.
pub struct Bm25Search {
    index: Index,
    schema: ChunkSchema,
    reader: IndexReader,
}

impl Bm25Search {
    /// Create a BM25 search instance from an existing Tantivy Index
    ///
    /// This is useful when you already have an Index instance (e.g., from UnifiedIndexer)
    pub fn from_index(index: Index) -> Result<Self, Box<dyn std::error::Error + Send>> {
        let schema = ChunkSchema::new();
        let reader = index
            .reader()
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send>)?;

        Ok(Self {
            index,
            schema,
            reader,
        })
    }

    /// Search for chunks matching a query
    ///
    /// Returns chunks with their BM25 scores, sorted by relevance (highest first).
    /// The query is parsed against content, symbol_name, and docstring fields.
    /// `symbol_name` and `docstring` receive field boosts so name/doc matches
    /// outrank incidental body token hits.
    pub fn search(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<(ChunkId, f32, CodeChunk)>, Box<dyn std::error::Error + Send>> {
        let searcher = self.reader.searcher();
        let (query, _) = self
            .parse(query)
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send>)?;

        // Search with limit
        let top_docs = searcher
            .search(&query, &TopDocs::with_limit(limit))
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send>)?;

        // Convert Tantivy results to our format
        let mut results = Vec::new();
        for (score, doc_address) in top_docs {
            let doc: TantivyDocument = searcher
                .doc(doc_address)
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send>)?;

            // Extract chunk_id
            let chunk_id_str = doc
                .get_first(self.schema.chunk_id)
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Missing chunk_id field",
                    )) as Box<dyn std::error::Error + Send>
                })?;
            let chunk_id = ChunkId::from_string(chunk_id_str).map_err(|e| {
                Box::new(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("{:?}", e),
                )) as Box<dyn std::error::Error + Send>
            })?;

            // Deserialize CodeChunk from JSON
            let chunk_json = doc
                .get_first(self.schema.chunk_json)
                .and_then(|v| v.as_str())
                .ok_or_else(|| {
                    Box::new(std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "Missing chunk_json field",
                    )) as Box<dyn std::error::Error + Send>
                })?;
            let chunk: CodeChunk = serde_json::from_str(chunk_json)
                .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send>)?;

            results.push((chunk_id, score, chunk));
        }

        Ok(results)
    }

    /// How [`Bm25Search::search`] reads `query`: refused (no term, or only exclusions), as
    /// written, or as its plain terms when the strict parser rejects it.
    pub fn query_reading(&self, query: &str) -> Result<QueryReading, SearchError> {
        self.parse(query).map(|(_, reading)| reading)
    }

    /// The one parse of a query: [`plain_query`] refuses a query with no included term; the
    /// strict parser reads the rest as written, and the plain terms stand in when it rejects them.
    fn parse(&self, query: &str) -> Result<(Box<dyn Query>, QueryReading), SearchError> {
        let plain = plain_query(query)?;
        // Parse query across multiple fields with explicit boosts. Tantivy's
        // QueryParser defaults every listed field to weight 1.0; schema comments
        // claim docstring is higher weight, but that only takes effect here.
        let mut query_parser = QueryParser::for_index(
            &self.index,
            vec![
                self.schema.content,     // Main code content (boost 1.0)
                self.schema.symbol_name, // Symbol names
                self.schema.docstring,   // Documentation
            ],
        );
        query_parser.set_field_boost(self.schema.symbol_name, SYMBOL_NAME_FIELD_BOOST);
        query_parser.set_field_boost(self.schema.docstring, DOCSTRING_FIELD_BOOST);
        if let Ok(parsed) = query_parser.parse_query(&query_without_stop_words(query)) {
            return Ok((parsed, QueryReading::AsWritten));
        }
        let parsed = query_parser
            .parse_query(&plain)
            .map_err(|e| SearchError::Bm25(Box::new(e)))?;
        Ok((parsed, QueryReading::PlainTerms(plain)))
    }

    /// Get the index for writing operations
    ///
    /// This allows external code to add documents to the index.
    pub fn index(&self) -> &Index {
        &self.index
    }

    /// Get the schema
    pub fn schema(&self) -> &ChunkSchema {
        &self.schema
    }

    /// Reload the index reader to see newly committed documents
    ///
    /// Call this after committing new documents to make them searchable.
    pub fn reload(&mut self) -> Result<(), Box<dyn std::error::Error + Send>> {
        self.reader
            .reload()
            .map_err(|e| Box::new(e) as Box<dyn std::error::Error + Send>)?;
        Ok(())
    }
}

// Make Bm25Search cloneable by sharing the reader via Arc
// This is needed for parallel execution in HybridSearch
impl Clone for Bm25Search {
    fn clone(&self) -> Self {
        Self {
            index: self.index.clone(),
            schema: self.schema.clone(),
            reader: self.reader.clone(),
        }
    }
}

#[cfg(test)]
#[path = "../tests/bm25_tests.rs"]
mod tests;
