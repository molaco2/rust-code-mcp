use super::*;

#[test]
fn built_in_profile_resolves_without_host_input() {
    let profile = resolve_profile("local-cpu-small", Path::new("unused")).unwrap();
    assert_eq!(profile.name(), "local-cpu-small");

    let remote = resolve_profile("openrouter-text-embedding-3-large", Path::new("unused")).unwrap();
    assert_eq!(remote.model_id.as_ref(), "openai/text-embedding-3-large");
    assert_eq!(remote.dim, 3072);
    assert_eq!(remote.max_len, 8191);
}
