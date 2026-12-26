use std::error::Error;
use std::path::{Path, PathBuf};
use std::{fs, io};

use rmc_engine_embedding_types::{
    CanonicalEndpoint, CostPolicy as C, DimensionWirePolicy as D, EmbeddingRuntime as Rt,
    EncodingFormat as F, EnvVarName, ProfileRegistry, ProfileRegistryError as Re, QueryPolicy,
    RemoteAuth, RemoteEndpointSpec, RemoteSpecError as Se,
};

use super::{
    EMBEDDING_PROFILES_ENV, EmbeddingProfilesConfigError as E, MAX_EMBEDDING_PROFILES_BYTES,
    load_embedding_profiles_file, load_host_embedding_profiles, parse_embedding_profiles_toml,
    resolve_default_embedding_profiles_path,
};

fn doc(name: &str, rt: &str, extra: &str) -> String {
    format!(
        "[[profile]]\nname = \"{name}\"\nruntime = \"{rt}\"\nmodel_id = \"m\"\ndim = 8\nmax_len = 16\n{extra}"
    )
}

fn check_err(err: E) -> E {
    let _: &(dyn Error + Send + Sync + 'static) = &err;
    let msg = err.to_string();
    assert!(!msg.ends_with('.') && msg.chars().next().is_some_and(char::is_lowercase));
    err
}

fn want_spec(ep: Option<&str>, key: Option<&str>, pol: (D, Option<F>, C)) -> RemoteEndpointSpec {
    let auth = key.map_or(RemoteAuth::None, |k| {
        RemoteAuth::BearerEnv(EnvVarName::parse(k).unwrap())
    });
    let endpoint = ep.map(|u| CanonicalEndpoint::parse(u, true).unwrap());
    RemoteEndpointSpec {
        endpoint,
        auth,
        dimensions: pol.0,
        encoding_format: pol.1,
        cost: pol.2,
    }
}

#[test]
fn parses_openrouter_and_openai_compatible_profiles() {
    let empty = parse_embedding_profiles_toml("").unwrap();
    assert!(!empty.has_custom_profiles());
    let md = include_str!("../../../README.md");
    let (_, rest) = md.split_once("```toml\n").unwrap();
    let (readme_toml, _) = rest.split_once("```").unwrap();
    let extra_toml = concat!(
        "\n[[profile]]\nname = \"or-ovr\"\nruntime = \"openrouter\"\nmodel_id = \"qwen/q3\"\ndim = 4096\nmax_len = 32768\napi_key_env = \"CUSTOM_OR_KEY\"\ncost = \"unmetered\"\nsend_dimensions = false\nencoding_format = \"base64\"\n",
        "[[profile]]\nname = \"lan\"\nruntime = \"openai-compatible\"\nendpoint = \"http://10.0.0.5:8080/v1/\"\nallow_insecure_http = true\nmodel_id = \"b\"\ndim = 384\nmax_len = 512\nquery_prefix = \"q: \"\nencoding_format = \"float\"\n",
    );
    let reg = parse_embedding_profiles_toml(&format!("{readme_toml}{extra_toml}")).unwrap();
    let v = reg.resolve("openrouter-voyage-code-4").unwrap();
    let ov = v.overlap_thresholds.unwrap();
    assert!(v.runtime == Rt::OpenRouter && (ov.baseline_milli, ov.family_milli) == (940, 955));
    assert!((ov.duplicate_milli, ov.similar_to_strong_milli) == (970, 930));
    assert!(v.tokenizer_model_id.as_deref() == Some("voyageai/voyage-code-4"));
    assert!((v.chunk_target_tokens, v.chunk_hard_max_tokens) == (768, 1024));
    assert!(v.query_policy.input_types() == Some(("document", "query")));

    let spec = |n| reg.resolve(n).unwrap().remote.unwrap();
    let (or_k, oa_k) = (Some("OPENROUTER_API_KEY"), Some("OPENAI_API_KEY"));
    let ol_ep = Some("http://127.0.0.1:11434/v1/embeddings");
    let oa_ep = Some("https://api.openai.com/v1/embeddings");
    let lan_ep = Some("http://10.0.0.5:8080/v1");
    let (p_or, p_ol) = ((D::Send, None, C::Metered), (D::Omit, None, C::Unmetered));
    let (p_ovr, p_lan) = (
        (D::Omit, Some(F::Base64), C::Unmetered),
        (D::Omit, Some(F::Float), C::Metered),
    );
    for (name, ep, key, pol) in [
        ("openrouter-voyage-code-4", None, or_k, p_or),
        ("or-ovr", None, Some("CUSTOM_OR_KEY"), p_ovr),
        ("local-ollama", ol_ep, None, p_ol),
        ("openai-3-small", oa_ep, oa_k, p_or),
        ("lan", lan_ep, None, p_lan),
    ] {
        assert_eq!(spec(name), want_spec(ep, key, pol));
    }

    let lan = reg.resolve("lan").unwrap();
    assert!(lan.runtime == Rt::OpenAiCompatible && lan.query_policy.format_query("x") == "q: x");
    assert!((lan.chunk_target_tokens, lan.chunk_hard_max_tokens) == (512, 512));
    assert!(reg.resolve("openai-3-small").unwrap().query_policy == QueryPolicy::None);
}

#[test]
fn rejects_invalid_toml_fields_policies_and_bounds() {
    let raw_err = |s: &str| check_err(parse_embedding_profiles_toml(s).unwrap_err());
    let e = raw_err(&doc("p", "openrouter", "api_key = \"sk\"\n"));
    assert!(matches!(e, E::Toml(_)) && e.source().is_some());
    assert!(matches!(raw_err(&doc("p", "local-cpu", "")), E::Toml(_)));

    let http_url = "endpoint = \"http://10.0.0.5/v1\"\n";
    let he = raw_err(&doc("p", "openai-compatible", http_url));
    assert!(matches!(he, E::RemoteSpec(Se::InsecureNonLoopbackHttp)));
    assert!(he.source().is_some());
    let ee = raw_err(&doc("p", "openrouter", "api_key_env = \"bad-name\"\n"));
    assert!(matches!(ee, E::RemoteSpec(Se::InvalidEnvVarName)));

    let inv = |s: &str, n: &str| {
        assert!(matches!(raw_err(s), E::InvalidProfile { reason, .. } if reason.contains(n)));
    };
    let qp_both = "query_prefix = \"q\"\ndocument_input_type = \"d\"";
    let bad_chunks = "chunk_target_tokens = 12\nchunk_hard_max_tokens = 8";
    for (extra, n) in [
        ("endpoint = \"https://x.test\"", "`endpoint`"),
        ("allow_insecure_http = false", "`allow_insecure_http`"),
        (qp_both, "policy"),
        ("document_input_type = \"d\"", "query policy"),
        ("query_prefix = \" \"", "query_prefix"),
        ("tokenizer_model_id = \" \"", "tokenizer_model_id"),
        (bad_chunks, "bounds"),
        ("chunk_hard_max_tokens = 32", "token bounds"),
    ] {
        inv(&doc("p", "openrouter", extra), n);
    }
    for (rt, m, d, mx, n) in [
        ("openai-compatible", "m", 8, 16, "missing `endpoint`"),
        ("openrouter", " ", 8, 16, "model_id"),
        ("openrouter", "m", 8, 0, "token bounds"),
        ("openrouter", "m", 0, 16, "dim"),
        ("openrouter", "m", 16385, 16, "dim"),
    ] {
        let head = format!("[[profile]]\nname = \"p\"\nruntime = \"{rt}\"\n");
        let tail = format!("model_id = \"{m}\"\ndim = {d}\nmax_len = {mx}\n");
        inv(&format!("{head}{tail}"), n);
    }
    for (b, f, d, s) in [
        (950, 940, 970, 930),
        (900, 950, 1001, 930),
        (900, 910, 920, 49),
    ] {
        let ov = format!(
            "overlap_thresholds = {{ baseline_milli = {b}, family_milli = {f}, duplicate_milli = {d}, similar_to_strong_milli = {s} }}\n"
        );
        inv(&doc("p", "openrouter", &ov), "overlap_thresholds");
    }
    let sh = raw_err(&doc("local-cpu-small", "openrouter", ""));
    assert!(matches!(sh, E::Registry(Re::ReservedBuiltInName { .. })) && sh.source().is_some());
}

#[test]
fn host_loader_xdg_precedence_and_file_confinement() {
    let tail = "rust-code-mcp/embedding_profiles.toml";
    let xdg_res = |x: &str, h: &str| {
        resolve_default_embedding_profiles_path(&|k| match k {
            "XDG_CONFIG_HOME" => Some(x.into()),
            "HOME" => Some(h.into()),
            _ => None,
        })
    };
    let p_tail = |b: &str| Some(PathBuf::from(b).join(tail));
    assert!(xdg_res("/h/xdg", "/h/home") == p_tail("/h/xdg") && xdg_res("rel", "rel").is_none());
    assert_eq!(xdg_res("rel", "/h/home"), p_tail("/h/home/.config"));

    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-data");
    fs::create_dir_all(&root).unwrap();
    let dir = tempfile::tempdir_in(&root).unwrap();
    let p = dir.path();
    let (xdg_f, env_f) = (p.join("xdg").join(tail), p.join("env.toml"));
    let (cli_f, miss) = (p.join("cli.toml"), p.join("missing.toml"));
    let xdg_s = p.join("xdg").to_str().unwrap().to_owned();
    let mk_env = |val: Option<&str>| {
        let (x, v) = (xdg_s.clone(), val.map(str::to_owned));
        move |k: &str| match k {
            "XDG_CONFIG_HOME" => Some(x.clone()),
            EMBEDDING_PROFILES_ENV => v.clone(),
            _ => None,
        }
    };
    let load_env = |v| load_host_embedding_profiles(None, &mk_env(v));
    assert_eq!(load_env(None).unwrap(), ProfileRegistry::default());

    fs::create_dir_all(xdg_f.parent().unwrap()).unwrap();
    fs::write(&xdg_f, doc("from-xdg", "openrouter", "")).unwrap();
    fs::write(&env_f, doc("from-env", "openrouter", "")).unwrap();
    fs::write(&cli_f, doc("from-cli", "openrouter", "")).unwrap();
    let pad = format!("  {} \n", env_f.display());
    assert!(load_env(Some(" ")).unwrap().resolve("from-xdg").is_ok());
    assert!(load_env(Some(&pad)).unwrap().resolve("from-env").is_ok());
    let cli_reg = load_host_embedding_profiles(Some(&cli_f), &mk_env(Some(&pad))).unwrap();
    assert!(cli_reg.resolve("from-cli").is_ok());
    assert!(matches!(
        load_env(Some("rel/p.toml")),
        Err(E::RelativePathRefused(_))
    ));

    let e1 = check_err(load_env(miss.to_str()).unwrap_err());
    let e2 = check_err(load_host_embedding_profiles(Some(&miss), &mk_env(None)).unwrap_err());
    for e in [e1, e2] {
        assert!(matches!(&e, E::Io { source, .. } if source.kind() == io::ErrorKind::NotFound));
        assert!(e.source().is_some());
    }
    let file_err = |f: &Path| check_err(load_embedding_profiles_file(f).unwrap_err());
    assert!(matches!(file_err(p), E::NotRegularFile(_)));
    let (big, utf8) = (p.join("big.toml"), p.join("utf8.toml"));
    fs::write(
        &big,
        vec![b' '; (MAX_EMBEDDING_PROFILES_BYTES + 1) as usize],
    )
    .unwrap();
    assert!(matches!(file_err(&big), E::FileTooLarge { .. }));
    fs::write(&utf8, [0xff, 0xfe]).unwrap();
    let ue = file_err(&utf8);
    assert!(matches!(ue, E::InvalidUtf8 { .. }) && ue.source().is_some());
    fs::write(&xdg_f, "unknown = true\n").unwrap();
    assert!(matches!(load_env(None), Err(E::Toml(_))));

    #[cfg(unix)]
    {
        let link = p.join("link.toml");
        std::os::unix::fs::symlink(&cli_f, &link).unwrap();
        assert!(matches!(file_err(&link), E::SymlinkRefused(_)));
        fs::remove_file(&xdg_f).unwrap();
        std::os::unix::fs::symlink(&miss, &xdg_f).unwrap();
        assert!(matches!(load_env(None), Err(E::SymlinkRefused(_))));
    }
}
