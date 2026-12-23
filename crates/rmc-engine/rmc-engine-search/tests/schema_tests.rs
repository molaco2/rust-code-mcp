
use super::*;

#[test]
fn test_schema_creation() {
    let schema = FileSchema::new();

    // Verify all fields exist in schema
    assert!(schema.schema.get_field("unique_hash").is_ok());
    assert!(schema.schema.get_field("relative_path").is_ok());
    assert!(schema.schema.get_field("content").is_ok());
    assert!(schema.schema.get_field("last_modified").is_ok());
    assert!(schema.schema.get_field("file_size").is_ok());
}

#[test]
fn test_schema_clone() {
    let schema1 = FileSchema::new();
    let schema2 = schema1.clone();

    // Both should have same field IDs
    assert_eq!(schema1.unique_hash, schema2.unique_hash);
    assert_eq!(schema1.relative_path, schema2.relative_path);
    assert_eq!(schema1.content, schema2.content);
    assert_eq!(schema1.last_modified, schema2.last_modified);
    assert_eq!(schema1.file_size, schema2.file_size);
}

#[test]
fn test_chunk_schema_creation() {
    let schema = ChunkSchema::new();

    // Verify all fields exist in schema
    assert!(schema.schema.get_field("chunk_id").is_ok());
    assert!(schema.schema.get_field("content").is_ok());
    assert!(schema.schema.get_field("symbol_name").is_ok());
    assert!(schema.schema.get_field("symbol_kind").is_ok());
    assert!(schema.schema.get_field("file_path").is_ok());
    assert!(schema.schema.get_field("module_path").is_ok());
    assert!(schema.schema.get_field("docstring").is_ok());
    assert!(schema.schema.get_field("chunk_json").is_ok());
}

#[test]
fn test_chunk_schema_clone() {
    let schema1 = ChunkSchema::new();
    let schema2 = schema1.clone();

    // Both should have same field IDs
    assert_eq!(schema1.chunk_id, schema2.chunk_id);
    assert_eq!(schema1.content, schema2.content);
    assert_eq!(schema1.symbol_name, schema2.symbol_name);
    assert_eq!(schema1.symbol_kind, schema2.symbol_kind);
    assert_eq!(schema1.file_path, schema2.file_path);
    assert_eq!(schema1.module_path, schema2.module_path);
    assert_eq!(schema1.docstring, schema2.docstring);
    assert_eq!(schema1.chunk_json, schema2.chunk_json);
}
