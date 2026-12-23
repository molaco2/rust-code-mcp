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

## Recommended Embedding Setup: OpenRouter API (`openrouter-voyage-code-4`)

Semantic and hybrid search (`by_content`, `similar_to`, `cluster`) work fastest with OpenRouter API embeddings — no local GPU or ONNX setup required (`~20k` items embed in under a minute for pennies, incremental updates take a few seconds).

Export your key once:

```sh
export OPENROUTER_API_KEY="sk-or-..."
```

- **`rmc` CLI:** defaults to `openrouter-voyage-code-4` automatically.
- **MCP clients (Claude Code, Cursor, Codex, Zed):** pass `OPENROUTER_API_KEY` in `.mcp.json` and pass `embedding_profile: "openrouter-voyage-code-4"` (or `"openrouter-qwen3-8b"`) on `prepare` / semantic queries.

Example `.mcp.json`:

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

Offline local fallbacks remain available (`local-cpu-small` via ONNX Runtime with `ORT_DYLIB_PATH`, or `local-qwen3-4b` / `local-qwen3-8b` under `--features local-cuda`).

---

## Using the `rmc` CLI

`bin/rmc-cli` builds `rmc`, a standalone `clap` v4 CLI client with zero first-party workspace dependencies, offline `-h`/`--help`, shell completions, and interactive `rmc repl`:

```sh
# Prepare hypergraph, BM25, and Voyage Code 4 embeddings for any Rust workspace
./target/release/rmc -w /path/to/rust-workspace workspace prepare all --embed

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
