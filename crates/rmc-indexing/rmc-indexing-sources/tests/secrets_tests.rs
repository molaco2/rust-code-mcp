use super::*;

#[cfg(test)]
impl SecretsScanner {
    /// Check if content should be excluded from indexing
    ///
    /// Returns true if any secrets are detected. Callers that must report the
    /// reason use [`SecretsScanner::scan`] directly.
    #[cfg(test)]
    pub(crate) fn should_exclude(&self, content: &str) -> bool {
        !self.scan(content).is_empty()
    }

    /// Get a summary of what secrets were found
    ///
    /// Rule ids and line numbers only — never the matched text.
    #[cfg(test)]
    pub(crate) fn scan_summary(&self, content: &str) -> String {
        let findings = self.scan(content);

        if findings.is_empty() {
            return "No secrets detected".to_string();
        }

        let mut summary = format!("Found {} potential secret(s):\n", findings.len());

        for finding in &findings {
            summary.push_str(&format!(
                "  - {} at line {}\n",
                finding.rule_id, finding.line
            ));
        }

        summary
    }
}

/// Credential-shaped fixtures are assembled at run time on purpose: no
/// literal in this file may match a detector pattern, or the scanner would
/// hide its own source. None of these values is a real credential.
fn shaped(prefix: &str, body: &str) -> String {
    format!("{prefix}{body}")
}

fn aws_key() -> String {
    shaped("AKIA", "QZRTMNBVCXWLKJHG")
}

fn github_token() -> String {
    shaped("ghp_", "K7mQx2Vt9RbNc4Wp1ZsLd6Hj3FgYu5Ao8Ei0")
}

fn jwt() -> String {
    format!(
        "{}.{}.{}",
        shaped("eyJ", "hbGciOiJIUzI1NiJ9"),
        shaped("eyJ", "zdWIiOiJRN3JUZlYifQ"),
        "Kq3nVt7bXs1Ld9Fw2Zm4Rp6Yc8Ha0Jg"
    )
}

#[test]
fn real_shaped_key_in_plain_source_is_detected() {
    let scanner = SecretsScanner::new();
    let content = format!("const AWS_KEY = \"{}\";", aws_key());

    assert!(scanner.should_exclude(&content));

    let findings = scanner.scan(&content);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].rule_id, "aws_access_key_id");
    assert_eq!(findings[0].line, 1);
}

#[test]
fn skip_record_carries_rule_id_and_line_but_never_the_match() {
    let scanner = SecretsScanner::new();
    let key = aws_key();
    let content = format!("fn main() {{\n    let key = \"{key}\";\n}}\n");

    let summary = scanner.scan_summary(&content);
    assert!(summary.contains("aws_access_key_id"), "{summary}");
    assert!(summary.contains("line 2"), "{summary}");
    assert!(
        !summary.contains(&key),
        "a skip summary must never repeat the matched text"
    );
}

#[test]
fn documented_example_key_in_a_test_module_is_indexed() {
    let scanner = SecretsScanner::new();
    // Shape of the false positives this repo hit: a documentation key used
    // as an indexing fixture inside the trailing test module.
    let content = "pub fn probe() {}\n\
#[cfg(test)]\n\
mod tests {\n\
    #[test]\n\
    fn fixture() {\n\
        let content = r#\"const AWS_KEY = \"AKIAIOSFODNN7EXAMPLE\";\"#;\n\
        assert!(!content.is_empty());\n\
    }\n\
}\n";

    assert!(
        scanner.scan(content).is_empty(),
        "{}",
        scanner.scan_summary(content)
    );
}

#[test]
fn real_shaped_key_in_a_test_module_is_still_excluded() {
    let scanner = SecretsScanner::new();
    let content = format!(
        "pub fn probe() {{}}\n\
#[cfg(test)]\n\
mod tests {{\n\
    const KEY: &str = \"{}\";\n\
}}\n",
        aws_key()
    );

    let findings = scanner.scan(&content);
    assert_eq!(findings.len(), 1, "{}", scanner.scan_summary(&content));
    assert_eq!(findings[0].rule_id, "aws_access_key_id");
    assert_eq!(findings[0].line, 4);
}

#[test]
fn detector_pattern_definitions_and_comments_are_indexed() {
    let scanner = SecretsScanner::new();
    let content = "\
/// Example token: ghp_1234567890abcdefghijklmnopqrstuvwxyz\n\
let rule = Regex::new(r\"ghp_1234567890abcdefghijklmnopqrstuvwxyz\").unwrap();\n";

    assert!(
        scanner.scan(content).is_empty(),
        "{}",
        scanner.scan_summary(content)
    );
}

#[test]
fn real_shaped_token_on_a_comment_line_is_still_excluded() {
    let scanner = SecretsScanner::new();
    let content = format!("// leftover: {}\n", github_token());

    let findings = scanner.scan(&content);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].rule_id, "github_personal_access_token");
}

#[test]
fn private_key_header_needs_key_material_to_exclude() {
    let scanner = SecretsScanner::new();
    let truncated = "\
#[cfg(test)]\n\
mod tests {\n\
    const PEM: &str = \"-----BEGIN RSA PRIVATE KEY-----\n\
MIIEpAIBAAKCAQEA...\n\
-----END RSA PRIVATE KEY-----\";\n\
}\n";
    assert!(
        scanner.scan(truncated).is_empty(),
        "{}",
        scanner.scan_summary(truncated)
    );

    let with_material = format!(
        "#[cfg(test)]\n\
mod tests {{\n\
    const PEM: &str = \"-----BEGIN RSA PRIVATE KEY-----\n\
{}\n\
-----END RSA PRIVATE KEY-----\";\n\
}}\n",
        shaped(
            "MIIEpAIBAAKCAQEAvQ7rTfV2Zm4Rp6",
            "Yc8Ha0JgKq3nVt7bXs1Ld9Fw2Zm4Rp6Yc8"
        )
    );
    let findings = scanner.scan(&with_material);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].rule_id, RULE_PRIVATE_KEY);
    assert_eq!(findings[0].line, 3);
}

#[test]
fn documentation_jwt_is_indexed_but_a_real_shaped_one_is_not() {
    let scanner = SecretsScanner::new();
    // The jwt.io sample: its payload decodes to counting/placeholder data.
    let documented = "\
#[cfg(test)]\n\
mod tests {\n\
    const TOKEN: &str = \"eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c\";\n\
}\n";
    assert!(
        scanner.scan(documented).is_empty(),
        "{}",
        scanner.scan_summary(documented)
    );

    let opaque = format!(
        "#[cfg(test)]\nmod tests {{\n    const TOKEN: &str = \"{}\";\n}}\n",
        jwt()
    );
    let findings = scanner.scan(&opaque);
    assert_eq!(findings.len(), 1, "{}", scanner.scan_summary(&opaque));
    assert_eq!(findings[0].rule_id, RULE_JWT);
}

#[test]
fn real_shaped_password_assignment_is_excluded() {
    let scanner = SecretsScanner::new();
    let content = format!("let config = \"{}='Vt7bXs1Ld9Fw'\";\n", "password");

    let findings = scanner.scan(&content);
    assert_eq!(findings.len(), 1);
    assert_eq!(findings[0].rule_id, "generic_secret_assignment");
}

#[test]
fn test_safe_content() {
    let scanner = SecretsScanner::new();
    let content = r#"
fn main() {
    println!("Hello, world!");
}

const MAX_SIZE: usize = 1024;
let api_url = "https://api.example.com";
        "#;

    assert!(!scanner.should_exclude(content));
    assert!(scanner.scan(content).is_empty());
}

#[test]
fn test_scan_summary() {
    let scanner = SecretsScanner::new();

    let safe = "fn test() {}";
    assert!(scanner.scan_summary(safe).contains("No secrets detected"));

    let summary = scanner.scan_summary(&format!("const KEY = \"{}\";", aws_key()));
    assert!(summary.contains("Found 1 potential secret"));
    assert!(summary.contains("aws_access_key_id"));
}

#[test]
fn test_multiple_secrets() {
    let scanner = SecretsScanner::new();
    let content = format!(
        "const AWS_KEY = \"{}\";\nconst GITHUB_TOKEN = \"{}\";\n",
        aws_key(),
        github_token()
    );

    let findings = scanner.scan(&content);
    assert_eq!(findings.len(), 2);
    assert_eq!(findings[0].line, 1);
    assert_eq!(findings[1].line, 2);
}

/// TM-10: the workspace sources this scanner used to hide must index.
#[test]
fn previously_hidden_workspace_sources_are_indexed() {
    let scanner = SecretsScanner::new();
    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));

    for relative in [
        "src/secrets.rs",
        "../rmc-indexing-bm25/src/unified.rs",
        "../../rmc-runtime/rmc-runtime-search/src/readiness.rs",
    ] {
        let Ok(content) = std::fs::read_to_string(manifest.join(relative)) else {
            continue;
        };
        assert!(
            scanner.scan(&content).is_empty(),
            "{relative} must stay indexable: {}",
            scanner.scan_summary(&content)
        );
    }
}
