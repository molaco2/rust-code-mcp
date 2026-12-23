# Contributing to `molaco2/rust-code-mcp`

This repository is part of a three-repo sibling DAG:

- [`molaco2/rust-frontend`](https://github.com/molaco2/rust-frontend) — parser, static Cargo planner, hypergraph builder, store, and query engine (`0` `tokio`, `0` `rmcp`, `0` `rmc-edit` crates)
- [`molaco2/rust-edit`](https://github.com/molaco2/rust-edit) — semantic edit engine, stateless `PlanToken` driver, and `rust-edit` CLI (`0` `tokio`, `0` `rmcp` crates)
- [`molaco2/rust-code-mcp`](https://github.com/molaco2/rust-code-mcp) — MCP server, hybrid BM25 + semantic search, `rmc` CLI, and opt-in `--features rust-edit` bridge

## Issue-First Policy

Open an issue or discussion **before** submitting non-trivial pull requests. Unsolicited large refactors or drive-by AI-generated pull requests that ignore repository boundaries or engineering standards will be closed.

## Engineering Standards

1. **Preserve the 3-repo DAG and lockfile isolation:**
   - Never add `rmcp`, `tokio`, or `rmc-edit*` dependencies to `rust-frontend`.
   - Never add `rmcp` or `tokio` dependencies to `rust-edit`.
   - Default `rust-code-mcp` builds must link `0` `rust-edit` crates, `0` `rmc-gates`, and `0` `rmc-input-capture`.
2. **Keep code minimal and explicit:**
   - Prefer deleting or reusing existing infrastructure over adding parallel abstractions.
   - No `unsafe` unless strictly justified and documented with `// SAFETY:`.
   - Avoid `.unwrap()` / `.expect()` in production `src/` paths; return typed errors.
   - Keep functions focused, readable, and `cargo fmt --check` clean.
3. **Verify before opening a PR:**
   - Run `cargo fmt -- --check`.
   - Run `cargo check --workspace --locked` and targeted `cargo test` commands covering your change.
   - If your change spans `rust-frontend` or `rust-edit`, update `.github/companion-revisions.json`.

## Licensing & Sign-Off

Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this repository shall be dual-licensed under **`MIT OR Apache-2.0`** (see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)), without any additional terms or conditions.
