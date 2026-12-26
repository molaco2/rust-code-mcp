use super::*;

#[test]
fn canonical_endpoint_and_auth_invariants() {
    use RemoteSpecError as E;

    let raw_https = "HTTPS://API.OpenAI.com:443/v1/embeddings/";
    let https = CanonicalEndpoint::parse(raw_https, false).unwrap();
    assert_eq!(https.as_str(), "https://api.openai.com/v1/embeddings");
    assert!(!https.is_loopback());

    for (raw, expected) in [
        ("http://LOCALHOST:80/", "http://localhost"),
        ("http://a.localhost:8080/v1/", "http://a.localhost:8080/v1"),
        ("http://127.0.0.2:8080/v1/e", "http://127.0.0.2:8080/v1/e"),
        ("http://[0:0:0:0:0:0:0:1]:80/", "http://[::1]"),
        ("http://[0:0:0:0:0:0:0:1]:8080/v1/", "http://[::1]:8080/v1"),
    ] {
        let ep = CanonicalEndpoint::parse(raw, false).unwrap();
        assert_eq!((ep.as_str(), ep.is_loopback()), (expected, true));
    }

    let lan = CanonicalEndpoint::parse("http://10.0.0.5:8000/v1/", true).unwrap();
    assert!(lan.as_str() == "http://10.0.0.5:8000/v1" && !lan.is_loopback());

    for (raw, expected) in [
        ("", E::EmptyEndpoint),
        ("   ", E::EmptyEndpoint),
        ("ftp://api.openai.com/v1", E::UnsupportedScheme),
        ("api.openai.com/v1", E::UnsupportedScheme),
        ("https://u:p@api.openai.com/v1", E::ForbiddenUrlComponent),
        ("https://api.openai.com/v1?k=1", E::ForbiddenUrlComponent),
        ("https://api.openai.com/v1#frag", E::ForbiddenUrlComponent),
        ("https://x.test/v1/./embeddings", E::ForbiddenUrlComponent),
        ("https://x.test/v1/../embeddings", E::ForbiddenUrlComponent),
        ("https://x.test/v1//embeddings", E::ForbiddenUrlComponent),
        ("http://[::1]:8080///", E::ForbiddenUrlComponent),
        ("https:///v1", E::InvalidAuthority),
        ("https://api.openai.com:0/v1", E::InvalidAuthority),
        ("https://api.openai.com:+80/v1", E::InvalidAuthority),
        ("https://[::1/v1", E::InvalidAuthority),
        ("https://[::1]extra/v1", E::InvalidAuthority),
        ("https://bad..host/v1", E::InvalidAuthority),
        ("https://-bad.host/v1", E::InvalidAuthority),
        ("https://999.999.999.999/v1", E::InvalidAuthority),
        ("https://127.0.0.01/v1", E::InvalidAuthority),
        ("https://127.1/v1", E::InvalidAuthority),
        ("https://api.openai.com/v1\\a", E::InvalidAuthority),
        ("https://api.openai.com/v1 ", E::InvalidAuthority),
        ("http://api.openai.com/v1", E::InsecureNonLoopbackHttp),
        ("http://[2001:db8::1]:8080/v1", E::InsecureNonLoopbackHttp),
    ] {
        assert_eq!(CanonicalEndpoint::parse(raw, false), Err(expected));
    }

    let key = EnvVarName::parse("OPENROUTER_API_KEY").unwrap();
    assert_eq!(key.as_str(), "OPENROUTER_API_KEY");
    assert_eq!(EnvVarName::parse("_K1").unwrap().as_str(), "_K1");
    for bad in ["", "1BAD", "lower", "A-B", "A B"] {
        assert_eq!(EnvVarName::parse(bad), Err(E::InvalidEnvVarName));
    }
    assert_eq!(EncodingFormat::Float.as_wire_str(), Some("float"));
    assert_eq!(EncodingFormat::Base64.as_wire_str(), Some("base64"));
    assert_eq!(EncodingFormat::Omit.as_wire_str(), None);

    let spec = |cost, encoding_format| RemoteEndpointSpec {
        endpoint: Some(https.clone()),
        auth: RemoteAuth::BearerEnv(key.clone()),
        dimensions: DimensionWirePolicy::Send,
        encoding_format,
        cost,
    };
    assert!(spec(CostPolicy::Metered, Some(EncodingFormat::Float)).is_metered());
    assert!(!spec(CostPolicy::Unmetered, None).is_metered());
}
