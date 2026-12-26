use super::super::backend::EmbeddingRuntime;
use super::super::remote_spec as rs;
use super::super::util::arc;
use super::*;

fn custom(name: &str, cost: rs::CostPolicy) -> EmbeddingProfile {
    let mut p = EmbeddingProfile::parse("local-gpu-small").unwrap();
    p.name = arc(name);
    p.runtime = EmbeddingRuntime::OpenRouter;
    p.model_id = arc(&format!("vendor/{name}"));
    p.local_loader = None;
    p.remote = Some(rs::RemoteEndpointSpec {
        endpoint: None,
        auth: rs::RemoteAuth::None,
        dimensions: rs::DimensionWirePolicy::Omit,
        encoding_format: None,
        cost,
    });
    p
}

#[test]
fn registry_resolves_custom_and_rejects_collisions() {
    use ProfileRegistryError as E;

    let local_be = EmbeddingBackend::default();
    let def = ProfileRegistry::default();
    assert!(!def.has_custom_profiles());
    assert_eq!(def.resolve("LOCAL-GPU-SMALL").unwrap(), local_be.profile);
    for name in ["missing", "openrouter-text-embedding-3-large"] {
        let err = def.resolve(name).unwrap_err();
        assert!(matches!(err, E::UnknownProfile { .. }) && err.to_string().contains("expected"));
    }

    let m = custom("custom-remote", rs::CostPolicy::Metered);
    let u = custom("local-proxy", rs::CostPolicy::Unmetered);
    let reg = ProfileRegistry::from_custom(vec![m.clone(), u.clone()]).unwrap();
    assert!(reg.has_custom_profiles() && reg.accepted_names().contains(&"custom-remote"));
    assert_eq!(reg.resolve("CUSTOM-REMOTE").unwrap(), m);
    let m_be = EmbeddingBackend::from_profile(m);
    let u_be = EmbeddingBackend::from_profile(u);
    assert!(m_be.is_metered() && !u_be.is_metered() && !local_be.is_metered());
    let (m_id, local_id) = (m_be.identity(), local_be.identity());
    assert_eq!(reg.name_for_identity(&m_id), Some("custom-remote"));
    assert_eq!(reg.name_for_identity(&local_id), Some("local-gpu-small"));
    assert_eq!(reg.name_for_identity("emb;v=2;rt=openrouter"), None);

    let mk_one = |n| ProfileRegistry::from_custom(vec![custom(n, rs::CostPolicy::Metered)]);
    for n in ["local-cpu-small", "LOCAL-GPU-SMALL"] {
        assert!(matches!(mk_one(n), Err(E::ReservedBuiltInName { .. })));
    }
    for n in ["", "Upper", "bad name", "-bad", ".bad", &"a".repeat(65)] {
        assert!(matches!(mk_one(n), Err(E::InvalidProfileName { .. })));
    }
    let d = custom("dup-one", rs::CostPolicy::Metered);
    let dup_err = ProfileRegistry::from_custom(vec![d.clone(), d]);
    assert!(matches!(dup_err, Err(E::DuplicateProfileName { .. })));
}
