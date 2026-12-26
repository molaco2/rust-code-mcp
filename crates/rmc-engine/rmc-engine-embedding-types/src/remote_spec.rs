//! Validated remote embedding endpoint and wire-policy domain types.

use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::Arc;

use thiserror::Error;

use super::util::arc;

/// Validation errors for remote endpoint specifications.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum RemoteSpecError {
    #[error("endpoint URL must not be empty")]
    EmptyEndpoint,
    #[error("endpoint URL must use http:// or https://")]
    UnsupportedScheme,
    #[error("endpoint URL must not contain userinfo, query, fragment, or dot/empty path segments")]
    ForbiddenUrlComponent,
    #[error("endpoint URL has invalid host or port")]
    InvalidAuthority,
    #[error("plain http:// endpoint requires a loopback host unless allow_insecure_http is set")]
    InsecureNonLoopbackHttp,
    #[error("environment variable name must match [A-Z_][A-Z0-9_]*")]
    InvalidEnvVarName,
}

/// Canonicalized `http://` or `https://` endpoint URL with private validated
/// state.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct CanonicalEndpoint {
    url: Arc<str>,
    loopback: bool,
}

impl CanonicalEndpoint {
    /// Parse and canonicalize an endpoint URL, requiring loopback for `http://`
    /// unless `allow_insecure_http` is set.
    pub fn parse(raw: &str, allow_insecure_http: bool) -> Result<Self, RemoteSpecError> {
        use RemoteSpecError as E;

        if raw.trim().is_empty() {
            return Err(E::EmptyEndpoint);
        }
        if raw.bytes().any(|b| b <= b' ' || b >= 0x7f || b == b'\\') {
            return Err(E::InvalidAuthority);
        }
        let (raw_scheme, rest) = raw.split_once("://").ok_or(E::UnsupportedScheme)?;
        let (scheme, default_port) = match () {
            () if raw_scheme.eq_ignore_ascii_case("http") => ("http", 80u16),
            () if raw_scheme.eq_ignore_ascii_case("https") => ("https", 443u16),
            () => return Err(E::UnsupportedScheme),
        };
        let (auth, raw_path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
        if rest.contains(['?', '#']) || auth.contains('@') {
            return Err(E::ForbiddenUrlComponent);
        }
        let path = raw_path.strip_suffix('/').unwrap_or(raw_path);
        if let Some(rel) = path.strip_prefix('/')
            && rel.split('/').any(|seg| matches!(seg, "" | "." | ".."))
        {
            return Err(E::ForbiddenUrlComponent);
        }
        let (host, port, loopback) = parse_authority(auth)?;
        if scheme == "http" && !loopback && !allow_insecure_http {
            return Err(E::InsecureNonLoopbackHttp);
        }
        let url = match port.filter(|&p| p != default_port) {
            Some(p) => format!("{scheme}://{host}:{p}{path}"),
            None => format!("{scheme}://{host}{path}"),
        };
        Ok(Self {
            url: arc(&url),
            loopback,
        })
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.url
    }

    #[must_use]
    pub fn is_loopback(&self) -> bool {
        self.loopback
    }
}

fn parse_authority(auth: &str) -> Result<(String, Option<u16>, bool), RemoteSpecError> {
    use RemoteSpecError::InvalidAuthority;

    let (host, tail, loopback) = if let Some(rest) = auth.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']').ok_or(InvalidAuthority)?;
        let ip: Ipv6Addr = addr.parse().map_err(|_| InvalidAuthority)?;
        (format!("[{ip}]"), tail, ip.is_loopback())
    } else {
        let (h, tail) = auth.find(':').map_or((auth, ""), |i| auth.split_at(i));
        let host = h.to_ascii_lowercase();
        if host.is_empty() || !host.split('.').all(is_valid_label) {
            return Err(InvalidAuthority);
        }
        let last = host.rsplit_once('.').map_or(host.as_str(), |(_, s)| s);
        let loopback = if last.bytes().all(|b| b.is_ascii_digit()) {
            let ip: Ipv4Addr = host.parse().map_err(|_| InvalidAuthority)?;
            ip.is_loopback()
        } else {
            host == "localhost" || host.ends_with(".localhost")
        };
        (host, tail, loopback)
    };
    let port = match tail.strip_prefix(':') {
        None if tail.is_empty() => None,
        Some(p) if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => Some(
            p.parse::<u16>()
                .ok()
                .filter(|&n| n != 0)
                .ok_or(InvalidAuthority)?,
        ),
        _ => return Err(InvalidAuthority),
    };
    Ok((host, port, loopback))
}

fn is_valid_label(s: &str) -> bool {
    let ok_ch = |b: u8| b.is_ascii_alphanumeric() || b == b'-';
    !s.is_empty() && !s.starts_with('-') && !s.ends_with('-') && s.bytes().all(ok_ch)
}

/// Validated `[A-Z_][A-Z0-9_]*` environment variable name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct EnvVarName(Arc<str>);

impl EnvVarName {
    pub fn parse(raw: &str) -> Result<Self, RemoteSpecError> {
        let mut b = raw.bytes();
        let first = b
            .next()
            .is_some_and(|c| c.is_ascii_uppercase() || c == b'_');
        if !first || !b.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == b'_') {
            return Err(RemoteSpecError::InvalidEnvVarName);
        }
        Ok(Self(arc(raw)))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RemoteAuth {
    None,
    BearerEnv(EnvVarName),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DimensionWirePolicy {
    Send,
    Omit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EncodingFormat {
    Float,
    Base64,
    Omit,
}

impl EncodingFormat {
    #[must_use]
    pub fn as_wire_str(self) -> Option<&'static str> {
        match self {
            Self::Float => Some("float"),
            Self::Base64 => Some("base64"),
            Self::Omit => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CostPolicy {
    Metered,
    Unmetered,
}

/// Validated remote endpoint settings for a remote embedding profile.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RemoteEndpointSpec {
    pub endpoint: Option<CanonicalEndpoint>,
    pub auth: RemoteAuth,
    pub dimensions: DimensionWirePolicy,
    pub encoding_format: Option<EncodingFormat>,
    pub cost: CostPolicy,
}

impl RemoteEndpointSpec {
    #[must_use]
    pub fn is_metered(&self) -> bool {
        self.cost == CostPolicy::Metered
    }
}

#[cfg(test)]
#[path = "../tests/remote_spec-tests.rs"]
mod tests;
