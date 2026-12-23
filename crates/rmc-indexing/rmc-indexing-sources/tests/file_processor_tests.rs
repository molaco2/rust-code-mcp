
use super::*;

/// TM-10: a skip must name a rule and a line, and must never echo the match.
#[test]
fn secret_skip_reason_names_rule_and_line_without_the_match() {
    let processor = FileProcessor::new(1024);
    // Assembled at run time: no literal here may match a detector pattern.
    let key = format!("{}{}", "AKIA", "QZRTMNBVCXWLKJHG");
    let content = format!("fn main() {{}}\nconst AWS_KEY: &str = \"{key}\";\n");

    let error = processor
        .check_secrets(Path::new("src/lib.rs"), &content)
        .unwrap_err();
    let IndexingError::PolicySkip(reason) = &error else {
        panic!("secret content must be a policy skip, got {error:?}");
    };
    assert!(reason.contains("aws_access_key_id"), "{reason}");
    assert!(reason.contains("line 2"), "{reason}");
    assert!(
        !reason.contains(&key),
        "a skip reason must not repeat the match"
    );
}

/// TM-10: a documentation key quoted by a test fixture must stay indexable.
#[test]
fn documented_example_key_in_a_test_module_is_not_a_skip() {
    let processor = FileProcessor::new(1024);
    let content = "pub fn probe() {}\n\
#[cfg(test)]\n\
mod tests {\n\
    const FIXTURE: &str = \"const AWS_KEY = \\\"AKIAIOSFODNN7EXAMPLE\\\";\";\n\
}\n";

    assert!(
        processor
            .check_secrets(Path::new("src/lib.rs"), content)
            .is_ok()
    );
}

#[test]
fn size_and_sensitive_path_filters_are_pure() {
    let processor = FileProcessor::new(10);
    assert!(processor.should_process_file(Path::new("src/lib.rs"), 10));
    assert!(!processor.should_process_file(Path::new("src/lib.rs"), 11));
    assert!(!processor.should_process_file(Path::new("secrets/key.rs"), 1));
}
