use super::*;

#[test]
fn test_error_collector_creation() {
    let collector = ErrorCollector::new();
    assert_eq!(collector.get_errors().len(), 0);
}

#[test]
fn test_record_error() {
    let collector = ErrorCollector::new();

    collector.record(ErrorDetail {
        file_path: PathBuf::from("test.rs"),
        category: ErrorCategory::Permanent,
        message: "Permission denied".to_string(),
    });

    assert_eq!(collector.get_errors().len(), 1);
}

#[test]
fn test_get_errors() {
    let collector = ErrorCollector::new();

    collector.record(ErrorDetail {
        file_path: PathBuf::from("test1.rs"),
        category: ErrorCategory::Permanent,
        message: "Error 1".to_string(),
    });

    collector.record(ErrorDetail {
        file_path: PathBuf::from("test2.rs"),
        category: ErrorCategory::Transient,
        message: "Error 2".to_string(),
    });

    let errors = collector.get_errors();
    assert_eq!(errors.len(), 2);
}

#[test]
fn test_categorize_permanent_errors() {
    let error = IndexingError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "Permission denied",
    ));
    assert_eq!(categorize_error(&error), ErrorCategory::Permanent);

    let error = IndexingError::Io(std::io::Error::new(
        std::io::ErrorKind::NotFound,
        "File not found",
    ));
    assert_eq!(categorize_error(&error), ErrorCategory::Permanent);
}

#[test]
fn test_categorize_policy_skip() {
    let error = IndexingError::PolicySkip("contains secrets".into());
    assert_eq!(categorize_error(&error), ErrorCategory::PolicySkip);
}

#[test]
fn test_categorize_transient_errors() {
    let error = IndexingError::Io(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "Network timeout",
    ));
    assert_eq!(categorize_error(&error), ErrorCategory::Transient);
}
