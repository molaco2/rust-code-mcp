//! Host-configured custom embedding profile TOML parser and loader.

use std::error::Error;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::string::FromUtf8Error;
use std::sync::Arc;
use std::{fmt, fs};

use rmc_engine_embedding_types::{
    CanonicalEndpoint, CostPolicy, DimensionWirePolicy, EmbeddingProfile, EmbeddingRuntime,
    EncodingFormat, EnvVarName, OverlapThresholds, ProfileRegistry, ProfileRegistryError,
    QueryPolicy, RemoteAuth, RemoteEndpointSpec, RemoteSpecError,
};
use serde::Deserialize;

/// Environment variable specifying an explicit host embedding profiles TOML
/// path.
pub const EMBEDDING_PROFILES_ENV: &str = "RMC_EMBEDDING_PROFILES";
/// Maximum allowed byte size of a host embedding profiles TOML file (256 KiB).
pub const MAX_EMBEDDING_PROFILES_BYTES: u64 = 262_144;

const DEFAULT_CHUNK_TARGET_TOKENS: usize = 768;
const DEFAULT_CHUNK_HARD_MAX_TOKENS: usize = 1024;
const MAX_DIM: usize = 16_384;
const MIN_SIMILAR_TO_STRONG_MILLI: u16 = 50;
const MAX_THRESHOLD_MILLI: u16 = 1_000;

/// Typed errors for host embedding profile configuration parsing and loading.
#[derive(Debug)]
pub enum EmbeddingProfilesConfigError {
    Io {
        path: PathBuf,
        source: io::Error,
    },
    RelativePathRefused(PathBuf),
    SymlinkRefused(PathBuf),
    NotRegularFile(PathBuf),
    FileTooLarge {
        path: PathBuf,
        bytes: u64,
    },
    InvalidUtf8 {
        path: PathBuf,
        source: FromUtf8Error,
    },
    Toml(toml::de::Error),
    InvalidProfile {
        profile: String,
        reason: &'static str,
    },
    RemoteSpec(RemoteSpecError),
    Registry(ProfileRegistryError),
}

impl fmt::Display for EmbeddingProfilesConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => write!(f, "cannot read `{}`: {source}", path.display()),
            Self::RelativePathRefused(p) => {
                let d = p.display();
                write!(f, "relative embedding profiles path refused: `{d}`")
            }
            Self::SymlinkRefused(p) => write!(f, "symlink refused: `{}`", p.display()),
            Self::NotRegularFile(p) => write!(f, "not a regular file: `{}`", p.display()),
            Self::FileTooLarge { path, bytes } => {
                let d = path.display();
                write!(
                    f,
                    "file `{d}` exceeds {MAX_EMBEDDING_PROFILES_BYTES} bytes ({bytes})"
                )
            }
            Self::InvalidUtf8 { path, source } => {
                write!(f, "invalid UTF-8 in `{}`: {source}", path.display())
            }
            Self::Toml(err) => write!(f, "invalid embedding profiles TOML: {err}"),
            Self::InvalidProfile { profile, reason } => {
                write!(f, "invalid profile `{profile}`: {reason}")
            }
            Self::RemoteSpec(err) => write!(f, "invalid remote endpoint spec: {err}"),
            Self::Registry(err) => write!(f, "{err}"),
        }
    }
}

impl Error for EmbeddingProfilesConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::InvalidUtf8 { source, .. } => Some(source),
            Self::Toml(err) => Some(err),
            Self::RemoteSpec(err) => Some(err),
            Self::Registry(err) => Some(err),
            _ => None,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlProfileDocumentDto {
    #[serde(default)]
    profile: Vec<TomlProfileDto>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlProfileDto {
    name: String,
    runtime: TomlRuntimeDto,
    model_id: String,
    dim: usize,
    max_len: usize,
    endpoint: Option<String>,
    allow_insecure_http: Option<bool>,
    api_key_env: Option<String>,
    send_dimensions: Option<bool>,
    encoding_format: Option<TomlEncodingFormatDto>,
    cost: Option<TomlCostPolicyDto>,
    query_prefix: Option<String>,
    document_input_type: Option<String>,
    query_input_type: Option<String>,
    chunk_target_tokens: Option<usize>,
    chunk_hard_max_tokens: Option<usize>,
    tokenizer_model_id: Option<String>,
    overlap_thresholds: Option<TomlOverlapThresholdsDto>,
}

impl TomlProfileDto {
    fn err(&self, reason: &'static str) -> EmbeddingProfilesConfigError {
        EmbeddingProfilesConfigError::InvalidProfile {
            profile: self.name.clone(),
            reason,
        }
    }

    fn non_empty_arc(
        &self,
        reason: &'static str,
        val: &str,
    ) -> Result<Arc<str>, EmbeddingProfilesConfigError> {
        if val.trim().is_empty() {
            return Err(self.err(reason));
        }
        Ok(Arc::from(val))
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlRuntimeDto {
    Openrouter,
    OpenaiCompatible,
}
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlEncodingFormatDto {
    Float,
    Base64,
    Omit,
}
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "kebab-case")]
enum TomlCostPolicyDto {
    Metered,
    Unmetered,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
struct TomlOverlapThresholdsDto {
    baseline_milli: u16,
    duplicate_milli: u16,
    family_milli: u16,
    similar_to_strong_milli: u16,
}

/// Parse a host embedding profiles TOML document into a validated
/// [`ProfileRegistry`].
pub fn parse_embedding_profiles_toml(
    raw: &str,
) -> Result<ProfileRegistry, EmbeddingProfilesConfigError> {
    let doc: TomlProfileDocumentDto =
        toml::from_str(raw).map_err(EmbeddingProfilesConfigError::Toml)?;
    let profiles = doc
        .profile
        .into_iter()
        .map(build_profile)
        .collect::<Result<Vec<_>, _>>()?;
    ProfileRegistry::from_custom(profiles).map_err(EmbeddingProfilesConfigError::Registry)
}

fn build_profile(dto: TomlProfileDto) -> Result<EmbeddingProfile, EmbeddingProfilesConfigError> {
    let model_id = dto.non_empty_arc("field `model_id` must not be empty", &dto.model_id)?;
    if !(1..=MAX_DIM).contains(&dto.dim) {
        return Err(dto.err("dim must be within 1..=16384"));
    }
    let def_hard = DEFAULT_CHUNK_HARD_MAX_TOKENS.min(dto.max_len);
    let hard_max = dto.chunk_hard_max_tokens.unwrap_or(def_hard);
    let target = dto
        .chunk_target_tokens
        .unwrap_or(DEFAULT_CHUNK_TARGET_TOKENS.min(hard_max));
    if dto.max_len == 0 || target == 0 || target > hard_max || hard_max > dto.max_len {
        return Err(dto.err("invalid chunk/max_len token bounds"));
    }
    let tokenizer_model_id = match dto.tokenizer_model_id.as_deref() {
        Some(s) => Some(dto.non_empty_arc("field `tokenizer_model_id` must not be empty", s)?),
        None => None,
    };
    let overlap_thresholds = match dto.overlap_thresholds {
        Some(ov) => Some(build_overlap_thresholds(&dto, ov)?),
        None => None,
    };
    let query_policy = build_query_policy(&dto)?;
    let (runtime, remote) = build_remote_spec(&dto)?;
    Ok(EmbeddingProfile {
        name: Arc::from(dto.name),
        runtime,
        model_id,
        tokenizer_model_id,
        dim: dto.dim,
        max_len: dto.max_len,
        query_policy,
        chunk_target_tokens: target,
        chunk_hard_max_tokens: hard_max,
        local_loader: None,
        overlap_thresholds,
        remote: Some(remote),
    })
}

fn build_remote_spec(
    dto: &TomlProfileDto,
) -> Result<(EmbeddingRuntime, RemoteEndpointSpec), EmbeddingProfilesConfigError> {
    use CostPolicy::{Metered, Unmetered};
    use EmbeddingRuntime::{OpenAiCompatible, OpenRouter};

    let encoding_format = dto.encoding_format.map(|enc| match enc {
        TomlEncodingFormatDto::Float => EncodingFormat::Float,
        TomlEncodingFormatDto::Base64 => EncodingFormat::Base64,
        TomlEncodingFormatDto::Omit => EncodingFormat::Omit,
    });
    let parse_key = |v| EnvVarName::parse(v).map_err(EmbeddingProfilesConfigError::RemoteSpec);
    let (rt, endpoint, auth, def_dims, def_cost) = match dto.runtime {
        TomlRuntimeDto::Openrouter => {
            if dto.endpoint.is_some() {
                return Err(dto.err("`endpoint` is forbidden on `openrouter`"));
            }
            if dto.allow_insecure_http.is_some() {
                return Err(dto.err("`allow_insecure_http` is forbidden on `openrouter`"));
            }
            let key = parse_key(dto.api_key_env.as_deref().unwrap_or("OPENROUTER_API_KEY"))?;
            (OpenRouter, None, RemoteAuth::BearerEnv(key), true, Metered)
        }
        TomlRuntimeDto::OpenaiCompatible => {
            let Some(raw) = dto.endpoint.as_deref() else {
                return Err(dto.err("missing `endpoint` for `openai-compatible`"));
            };
            let ep = CanonicalEndpoint::parse(raw, dto.allow_insecure_http.unwrap_or(false))
                .map_err(EmbeddingProfilesConfigError::RemoteSpec)?;
            let def_cost = if ep.is_loopback() { Unmetered } else { Metered };
            let auth = match dto.api_key_env.as_deref() {
                Some(v) => RemoteAuth::BearerEnv(parse_key(v)?),
                None => RemoteAuth::None,
            };
            (OpenAiCompatible, Some(ep), auth, false, def_cost)
        }
    };
    let dimensions = if dto.send_dimensions.unwrap_or(def_dims) {
        DimensionWirePolicy::Send
    } else {
        DimensionWirePolicy::Omit
    };
    let cost = match dto.cost {
        Some(TomlCostPolicyDto::Metered) => Metered,
        Some(TomlCostPolicyDto::Unmetered) => Unmetered,
        None => def_cost,
    };
    let spec = RemoteEndpointSpec {
        endpoint,
        auth,
        dimensions,
        encoding_format,
        cost,
    };
    Ok((rt, spec))
}

fn build_query_policy(dto: &TomlProfileDto) -> Result<QueryPolicy, EmbeddingProfilesConfigError> {
    match (
        dto.query_prefix.as_deref(),
        dto.document_input_type.as_deref(),
        dto.query_input_type.as_deref(),
    ) {
        (None, None, None) => Ok(QueryPolicy::None),
        (Some(p), None, None) => {
            let p = dto.non_empty_arc("field `query_prefix` must not be empty", p)?;
            Ok(QueryPolicy::InstructionPrefix(p))
        }
        (None, Some(d), Some(q)) => {
            let document = dto.non_empty_arc("field `document_input_type` must not be empty", d)?;
            let query = dto.non_empty_arc("field `query_input_type` must not be empty", q)?;
            Ok(QueryPolicy::InputType { document, query })
        }
        _ => Err(dto.err("invalid query policy")),
    }
}

fn build_overlap_thresholds(
    dto: &TomlProfileDto,
    ov: TomlOverlapThresholdsDto,
) -> Result<OverlapThresholds, EmbeddingProfilesConfigError> {
    let in_range =
        (MIN_SIMILAR_TO_STRONG_MILLI..=MAX_THRESHOLD_MILLI).contains(&ov.similar_to_strong_milli);
    let ordered = ov.baseline_milli <= ov.family_milli
        && ov.family_milli <= ov.duplicate_milli
        && ov.duplicate_milli <= MAX_THRESHOLD_MILLI;
    if !(ordered && in_range) {
        return Err(dto.err("invalid overlap_thresholds"));
    }
    Ok(OverlapThresholds {
        baseline_milli: ov.baseline_milli,
        duplicate_milli: ov.duplicate_milli,
        family_milli: ov.family_milli,
        similar_to_strong_milli: ov.similar_to_strong_milli,
    })
}

/// Synchronously load and validate a host embedding profiles TOML file,
/// refusing symlinks, non-regular files, and files exceeding
/// [`MAX_EMBEDDING_PROFILES_BYTES`].
pub fn load_embedding_profiles_file(
    path: &Path,
) -> Result<ProfileRegistry, EmbeddingProfilesConfigError> {
    use EmbeddingProfilesConfigError as E;

    let p_buf = || path.to_path_buf();
    let io_err = |source| E::Io {
        path: p_buf(),
        source,
    };
    let sym_meta = fs::symlink_metadata(path).map_err(io_err)?;
    if sym_meta.file_type().is_symlink() {
        return Err(E::SymlinkRefused(p_buf()));
    }
    if !sym_meta.file_type().is_file() {
        return Err(E::NotRegularFile(p_buf()));
    }
    let file = fs::File::open(path).map_err(io_err)?;
    let open_meta = file.metadata().map_err(io_err)?;
    if !open_meta.is_file() {
        return Err(E::NotRegularFile(p_buf()));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (sym_meta.dev(), sym_meta.ino()) != (open_meta.dev(), open_meta.ino()) {
            return Err(E::SymlinkRefused(p_buf()));
        }
    }
    let mut bytes = Vec::new();
    let mut lim = file.take(MAX_EMBEDDING_PROFILES_BYTES + 1);
    lim.read_to_end(&mut bytes).map_err(io_err)?;
    let n = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if n > MAX_EMBEDDING_PROFILES_BYTES {
        return Err(E::FileTooLarge {
            path: p_buf(),
            bytes: n,
        });
    }
    let raw = String::from_utf8(bytes).map_err(|source| E::InvalidUtf8 {
        path: p_buf(),
        source,
    })?;
    parse_embedding_profiles_toml(&raw)
}

/// Resolve the host-only default XDG embedding profiles path.
#[must_use]
pub fn resolve_default_embedding_profiles_path(
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<PathBuf> {
    let base = env("XDG_CONFIG_HOME")
        .filter(|p| Path::new(p).is_absolute())
        .map(PathBuf::from)
        .or_else(|| {
            let home = env("HOME").filter(|p| Path::new(p).is_absolute())?;
            Some(PathBuf::from(home).join(".config"))
        })?;
    Some(base.join("rust-code-mcp/embedding_profiles.toml"))
}

/// Synchronously load host embedding profiles (`CLI > RMC_EMBEDDING_PROFILES >
/// XDG`).
pub fn load_host_embedding_profiles(
    explicit_path: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<ProfileRegistry, EmbeddingProfilesConfigError> {
    if let Some(raw) = explicit_path {
        return load_embedding_profiles_file(raw.to_str().map_or(raw, |s| Path::new(s.trim())));
    }
    if let Some(raw) = env(EMBEDDING_PROFILES_ENV) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            let path = Path::new(trimmed);
            if !path.is_absolute() {
                return Err(EmbeddingProfilesConfigError::RelativePathRefused(
                    path.to_path_buf(),
                ));
            }
            return load_embedding_profiles_file(path);
        }
    }
    let Some(default_path) = resolve_default_embedding_profiles_path(env) else {
        return Ok(ProfileRegistry::default());
    };
    match load_embedding_profiles_file(&default_path) {
        Err(EmbeddingProfilesConfigError::Io { source, .. })
            if source.kind() == io::ErrorKind::NotFound =>
        {
            Ok(ProfileRegistry::default())
        }
        other => other,
    }
}

#[cfg(test)]
#[path = "../tests/embedding_profiles-tests.rs"]
mod tests;
