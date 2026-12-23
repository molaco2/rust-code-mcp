
use super::*;

#[test]
fn test_env_file_exclusion() {
    let filter = SensitiveFileFilter::default();

    assert!(!filter.should_index(Path::new(".env")));
    assert!(!filter.should_index(Path::new(".env.local")));
    assert!(!filter.should_index(Path::new("config/.env.production")));
}

#[test]
fn test_credentials_exclusion() {
    let filter = SensitiveFileFilter::default();

    assert!(!filter.should_index(Path::new("config/credentials/api_key.txt")));
    assert!(!filter.should_index(Path::new("secrets/database.yml")));
    assert!(!filter.should_index(Path::new(".ssh/id_rsa")));
    assert!(!filter.should_index(Path::new("private_key.pem")));
}

#[test]
fn test_key_files_exclusion() {
    let filter = SensitiveFileFilter::default();

    assert!(!filter.should_index(Path::new("server.key")));
    assert!(!filter.should_index(Path::new("cert.pem")));
    assert!(!filter.should_index(Path::new("keystore.p12")));
}

#[test]
fn test_build_artifacts_exclusion() {
    let filter = SensitiveFileFilter::default();

    assert!(!filter.should_index(Path::new("target/debug/app")));
    assert!(!filter.should_index(Path::new("node_modules/package/index.js")));
    assert!(!filter.should_index(Path::new(".cargo/registry/cache")));
}

#[test]
fn test_git_exclusion() {
    let filter = SensitiveFileFilter::default();

    assert!(!filter.should_index(Path::new(".git/config")));
    assert!(!filter.should_index(Path::new(".git/hooks/pre-commit")));
}

#[test]
fn test_safe_files_allowed() {
    let filter = SensitiveFileFilter::default();

    assert!(filter.should_index(Path::new("src/main.rs")));
    assert!(filter.should_index(Path::new("README.md")));
    assert!(filter.should_index(Path::new("Cargo.toml")));
    assert!(filter.should_index(Path::new("lib/parser.rs")));
}

#[test]
fn test_secret_patterns() {
    let filter = SensitiveFileFilter::default();

    assert!(!filter.should_index(Path::new("config/secret_key.txt")));
    assert!(!filter.should_index(Path::new("passwords.txt")));
    assert!(!filter.should_index(Path::new("user_credentials.json")));
}
