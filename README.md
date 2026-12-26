# rust-code-mcp

A native Rust code-intelligence MCP server and CLI (`rmc`) built on a **zero-subprocess static Cargo planner**, an **in-memory semantic hypergraph**, **hybrid BM25 + semantic search**, and opt-in **stateless `PlanToken` verified source edits** (`--features rust-edit`) — without `rust-analyzer`.

## Three-Repository Architecture

The stack is deliberately split into three sibling repositories with physically isolated `Cargo.lock` boundaries:

```text
parent-dir/
  rust-frontend/     Parser, zero-subprocess static Cargo planner, hypergraph, store & query
                     (isolated Cargo.lock: 0 tokio, 0 rmcp, 0 rmc-edit)
  rust-edit/         Semantic edit engine, stateless PlanToken driver & standalone `rust-edit` CLI
                     (isolated Cargo.lock: 0 tokio, 0 rmcp; depends on ../rust-frontend)
  rust-code-mcp/     MCP server, hybrid BM25 + vector search & `rmc` CLI (this repo)
                     (depends on ../rust-frontend; links ../rust-edit only under `--features rust-edit`)
```

- **Default build (5 read-only tools, `0` edit crates):** `build_codemap`, `discover`, `observe`, `tool_schema`, and `workspace`.
- **Opt-in edit build (`--features rust-edit`, 7 tools):** adds `simulate` (dry-run edit planning, read-only checks, `delete_cascade`, optional `mint_token: true`) and `act` (stateless-token checked edits and journal recovery).
- **Compile-time write authority:** Setting legacy `RMC_MODE` refuses startup fail-closed in all builds.

Validated companion commits are pinned in [`.github/companion-revisions.json`](.github/companion-revisions.json).

---

## Quick Start (Build From Sibling Checkouts)

Clone all three repositories side by side:

```sh
git clone https://github.com/molaco2/rust-frontend.git
git clone https://github.com/molaco2/rust-edit.git
git clone https://github.com/molaco2/rust-code-mcp.git
cd rust-code-mcp
```

### Option 1: Build With Nix (Recommended — Linux & macOS)

The default dev shell is lightweight (CPU + API, no CUDA download):

```sh
nix develop --command cargo build --release --locked -p rust-code-mcp -p rmc-cli
```

With opt-in verified edit tools (`simulate` + `act`):

```sh
nix develop --command cargo build --release --locked -p rust-code-mcp --features rust-edit
```

For optional local NVIDIA CUDA embeddings (`--features local-cuda`, `x86_64-linux` only):

```sh
nix develop .#cuda --command cargo build --release --locked -p rust-code-mcp --features local-cuda
```

### Option 2: Standard Cargo (Nightly Rust)

```sh
cargo build --release --locked -p rust-code-mcp -p rmc-cli
```

---

## Embedding Profiles: Offline Local Default + Custom Remote Providers

Out of the box, `rust-code-mcp` and `rmc` run offline with zero API keys using built-in `local-cpu-small` (ONNX Runtime CPU via `ORT_DYLIB_PATH`), plus `local-gpu-small`, `local-qwen3-4b`, and `local-qwen3-8b` under `--features local-cuda`.

To use remote HTTP providers (`openrouter` or any `openai-compatible` `/v1/embeddings` endpoint such as local Ollama, vLLM, TEI, or OpenAI), define custom profiles in a **host-owned** TOML file (`--embedding-profiles PATH` > `RMC_EMBEDDING_PROFILES` > `~/.config/rust-code-mcp/embedding_profiles.toml`; workspace files are never read, and `endpoint` is the full POST embeddings URL):

```toml
[[profile]]
name = "openrouter-voyage-code-4"
runtime = "openrouter"
model_id = "voyageai/voyage-code-4"
tokenizer_model_id = "voyageai/voyage-code-4"
dim = 1024
max_len = 32000
document_input_type = "document"
query_input_type = "query"
overlap_thresholds = { baseline_milli = 940, duplicate_milli = 970, family_milli = 955, similar_to_strong_milli = 930 }

[[profile]]
name = "local-ollama"
runtime = "openai-compatible"
endpoint = "http://127.0.0.1:11434/v1/embeddings"
model_id = "nomic-embed-text"
dim = 768
max_len = 8192

[[profile]]
name = "openai-3-small"
runtime = "openai-compatible"
endpoint = "https://api.openai.com/v1/embeddings"
api_key_env = "OPENAI_API_KEY"
model_id = "text-embedding-3-small"
dim = 1536
max_len = 8191
send_dimensions = true
```

Example `.mcp.json` (offline default works with empty `env`; add `OPENROUTER_API_KEY` or `--embedding-profiles` when using custom remote profiles):

```json
{
  "mcpServers": {
    "rust-code-mcp": {
      "command": "/path/to/rust-code-mcp/target/release/rust-code-mcp",
      "args": [],
      "env": {
        "RUST_LOG": "info",
        "OPENROUTER_API_KEY": "sk-or-..."
      }
    }
  }
}
```

---

## Using the `rmc` CLI

`bin/rmc-cli` builds `rmc`, a standalone `clap` v4 CLI client with zero first-party workspace dependencies, offline `-h`/`--help`, shell completions, and interactive `rmc repl`:

```sh
# Prepare hypergraph, BM25, and default local-cpu-small embeddings (or pass --embedding-profile <name>)
./target/release/rmc -w /path/to/rust-workspace workspace prepare all --embed
./target/release/rmc -w /path/to/rust-workspace workspace prepare all --embed --embedding-profile openrouter-voyage-code-4

# Inspect workspace overview, callers, symbol bodies, and dead exports
./target/release/rmc -w /path/to/rust-workspace discover workspace-overview --metrics
./target/release/rmc -w /path/to/rust-workspace discover lookup my_crate::parse
./target/release/rmc -w /path/to/rust-workspace observe show-callers my_crate::parse --list callers
./target/release/rmc -w /path/to/rust-workspace discover structural dead-pub --crate my_crate

# Hybrid semantic + BM25 search and duplicate-pair clustering
./target/release/rmc -w /path/to/rust-workspace discover by-content "retry backoff" --mode hybrid
./target/release/rmc -w /path/to/rust-workspace discover cluster functions --crate my_crate --purpose duplicate-pairs --output-mode pairs

# Enable zsh completions (offline)
eval "$(./target/release/rmc completion zsh)"
```

---

## Companion Repositories

- [`rust-frontend`](https://github.com/molaco2/rust-frontend) — parser, static Cargo planner, hypergraph & store
- [`rust-edit`](https://github.com/molaco2/rust-edit) — semantic edit engine, driver & standalone `rust-edit` CLI
- Run `./target/release/rmc --help` or `tool_schema` on the MCP server for exhaustive offline tool schemas and flags.

---

## License

Dual-licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option (`MIT OR Apache-2.0`).

Vendored third-party crates under `vendor/` retain their original licenses (`vendor/fastembed/LICENSE` is `Apache-2.0`).
