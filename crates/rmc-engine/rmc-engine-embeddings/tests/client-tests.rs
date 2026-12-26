use std::ffi::OsString;
use std::net::SocketAddr;

use rmc_engine_embedding_types as et;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

use super::*;

async fn spawn_mock(count: usize) -> (SocketAddr, JoinHandle<Vec<(Option<String>, Value)>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = r#"{"data":[{"index":0,"embedding":[0.25,0.5,0.75,1.0]}]}"#;
    let len = body.len();
    let http = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n{body}"
    );
    let mut seen = Vec::with_capacity(count);
    let handle = tokio::spawn(async move {
        for _ in 0..count {
            let mut reader = BufReader::new(listener.accept().await.unwrap().0);
            let (mut auth, mut n, mut line) = (None, 0usize, String::new());
            while reader.read_line(&mut line).await.unwrap() > 0 && line != "\r\n" {
                if let Some((k, v)) = line.split_once(':') {
                    let v = v.trim();
                    if k.eq_ignore_ascii_case("authorization") {
                        auth = Some(v.to_string());
                    } else if k.eq_ignore_ascii_case("content-length") {
                        n = v.parse().unwrap();
                    }
                }
                line.clear();
            }
            let mut raw = vec![0u8; n];
            reader.read_exact(&mut raw).await.unwrap();
            let mut sock = reader.into_inner();
            sock.write_all(http.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
            seen.push((auth, serde_json::from_slice(&raw).unwrap()));
        }
        seen
    });
    (addr, handle)
}

fn compat(url: &str, key: Option<&str>, model: &str, qp: QueryPolicy) -> EmbeddingBackend {
    let mut p = et::EmbeddingProfile::parse("local-cpu-small").unwrap();
    (p.runtime, p.model_id, p.dim) = (EmbeddingRuntime::OpenAiCompatible, Arc::from(model), 4);
    (p.tokenizer_model_id, p.local_loader, p.query_policy) = (None, None, qp);
    let auth = key.map_or(et::RemoteAuth::None, |v| {
        et::RemoteAuth::BearerEnv(et::EnvVarName::parse(v).unwrap())
    });
    p.remote = Some(et::RemoteEndpointSpec {
        endpoint: Some(et::CanonicalEndpoint::parse(url, true).unwrap()),
        auth,
        dimensions: key.map_or(DimensionWirePolicy::Omit, |_| DimensionWirePolicy::Send),
        encoding_format: key.map(|_| EncodingFormat::Float),
        cost: key.map_or(et::CostPolicy::Unmetered, |_| et::CostPolicy::Metered),
    });
    EmbeddingBackend::from_profile(p)
}

#[test]
fn api_key_redaction_and_control_char_rejection() {
    let key = ApiKey::new("sk-secret-value".to_string());
    assert_eq!(key.as_str(), "sk-secret-value");
    assert!(format!("{key:?}") == "[REDACTED]" && format!("{key}") == "[REDACTED]");
    let none_res = resolve_remote_auth(&et::RemoteAuth::None, |_| panic!()).unwrap();
    assert!(none_res.is_none());

    let auth = et::RemoteAuth::BearerEnv(et::EnvVarName::parse("CUSTOM_EMBED_KEY").unwrap());
    let ok = resolve_remote_auth(&auth, |_| Ok("  sk-trimmed \n".into())).unwrap();
    assert_eq!(ok.unwrap().as_str(), "sk-trimmed");

    for s in ["   ", "sk-a\nb", "sk-a\x7fb"] {
        let msg = resolve_remote_auth(&auth, |_| Ok(s.into()))
            .unwrap_err()
            .to_string();
        assert!(msg.contains("CUSTOM_EMBED_KEY") && !msg.contains("sk-a"));
    }
    let miss = resolve_remote_auth(&auth, |_| Err(VarError::NotPresent));
    assert!(miss.unwrap_err().to_string().contains("CUSTOM_EMBED_KEY"));
    let non_utf8 = resolve_remote_auth(&auth, |_| Err(VarError::NotUnicode(OsString::new())));
    assert!(non_utf8.is_err() && resolve_api_key(|_| Ok("sk-or\rb".into())).is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn openai_compat_and_openrouter_wire_roundtrip() {
    let (addr, server) = spawn_mock(5).await;
    let url = format!("http://{addr}/v1/embeddings");
    let qp_pref = QueryPolicy::InstructionPrefix(Arc::from("search: "));
    let (doc, query) = (Arc::from("doc"), Arc::from("qry"));
    let ollama = compat(&url, None, "nomic", qp_pref);
    let qp_in = QueryPolicy::InputType {
        document: doc,
        query,
    };
    let bearer = compat(&url, Some("VOYAGE_KEY"), "m", qp_in);
    let mut or_p = bearer.profile.clone();
    or_p.runtime = EmbeddingRuntime::OpenRouter;
    let v_auth = et::RemoteAuth::BearerEnv(et::EnvVarName::parse("VOYAGE_KEY").unwrap());
    or_p.remote = Some(et::RemoteEndpointSpec {
        endpoint: None,
        auth: v_auth,
        dimensions: DimensionWirePolicy::Send,
        encoding_format: None,
        cost: et::CostPolicy::Metered,
    });
    let or_b = EmbeddingBackend::from_profile(or_p);
    let env = |base: &str| {
        let base = base.to_string();
        move |k: &str| match k {
            "VOYAGE_KEY" => Ok("sk-v".into()),
            "RUST_CODE_MCP_OPENROUTER_BASE_URL" => Ok(base.clone()),
            "RUST_CODE_MCP_OPENROUTER_ENCODING_FORMAT" => Ok("base64".into()),
            "RUST_CODE_MCP_OPENROUTER_PROVIDER_SORT" => Ok("price".into()),
            _ => Err(VarError::NotPresent),
        }
    };

    let bad_base = "http://127.0.0.1:9/wrong";
    for (b, base, d_in, q_in) in [
        (&ollama, bad_base, "fn a()", Some("alpha")),
        (&bearer, bad_base, "d", Some("q")),
        (&or_b, url.as_str(), "o", None),
    ] {
        let cli = OpenRouterEmbedder::new_with_env(b, env(base)).unwrap();
        let out = cli.embed_documents(vec![d_in.into()]).await.unwrap();
        assert_eq!(out.embeddings[0], [0.25, 0.5, 0.75, 1.0]);
        if let Some(q) = q_in {
            cli.embed_queries(vec![q.into()]).await.unwrap();
        }
    }

    let reqs = server.await.unwrap();
    assert!(reqs[0].0.is_none() && reqs[0].1["input"] == json!(["fn a()"]));
    for key in ["dimensions", "encoding_format", "input_type", "provider"] {
        assert!(reqs[0].1.get(key).is_none());
    }
    assert_eq!(reqs[1].1["input"], json!(["search: alpha"]));
    assert_eq!(reqs[2].0.as_deref(), Some("Bearer sk-v"));
    let r2 = &reqs[2].1;
    assert!(r2["dimensions"] == 4 && r2["encoding_format"] == "float");
    assert!(r2["input_type"] == "doc" && r2.get("provider").is_none());
    assert!(reqs[3].1["input_type"] == "qry" && reqs[4].0.as_deref() == Some("Bearer sk-v"));
    assert!(reqs[4].1["encoding_format"] == "base64" && reqs[4].1["provider"]["sort"] == "price");

    let mut missing = ollama;
    missing.profile.remote = None;
    assert!(OpenRouterEmbedder::new_with_env(&missing, env(bad_base)).is_err());
}
