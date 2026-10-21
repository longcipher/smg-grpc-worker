# smg-grpc-worker Agent Instructions

## Non-negotiables

- Surgical edits only: every changed line must trace to the request. No drive-by refactors, no reformatting untouched code, no deleting pre-existing dead code (mention it instead).
- Fix root causes. Never silence a warning, weaken a check, or patch a symptom to make a gate pass.
- Never report completion while any `just` gate below fails. Report the failure verbatim and stop.
- Stop and ask when a request is ambiguous, conflicts with existing conventions, or requires credentials, publishing, or destructive operations.
- When a correction reveals a missing rule, add one specific rule here ("always X for Y", never "be careful with Y"); delete rules that never catch real errors.

## Scope

- This workspace builds the SMG `VllmEngine` gRPC proxy: a Rust gRPC server that implements `proto/vllm_engine.proto` and proxies to a vLLM OpenAI-compatible HTTP backend. `docs/design.md` is the contract — read it before changing the protocol surface.
- The protocol is `package vllm.grpc.engine` with the `VllmEngine` service (`Generate`, `Embed`, `HealthCheck`, `Abort`, `GetModelInfo`, `GetServerInfo`, `GetTokenizer`). `proto/vllm_engine.proto` imports `common.proto`, which is not in `proto/` yet, so the proto set is incomplete.
- `crates/common` and `bin/cli-app` are still the upstream template placeholders (a shopping-cart example). The planned product crates are `bin/vllm-proxy/` and `crates/vllm-proxy/` (`server.rs`, `handler.rs`, `backend/{client,types,streaming,model_info}.rs`, `error.rs`).
- `README.md` is still the old template text and does not describe this project. `workspace.package.repository` is the placeholder `TODO` — set it before any publish.
- English only in code, comments, docs, and commit messages.

## Execution

- Parallelize aggressively: dispatch subagents for independent research, exploration, and implementation.
- NEVER run two `cargo` commands concurrently, and never overlap file edits with a running `cargo` command (`target/` file lock): finish edits, wait, then run.
- NEVER use `git worktree`. Edit the current branch in place.
- TDD for behavior changes: failing test first, smallest change to pass, then run `just test` again and fix the failures it exposes.

## Verification loop

After each feature or bug fix, in order; any failure means the task is not done:

```bash
just format
just lint
just test
```

`just lint` is the CI gate: `typos`, `rumdl`, `taplo fmt --check`, `cargo +nightly fmt --check`, `cargo +nightly clippy -D warnings`, `cargo machete`. `just ci` adds `test-all` and `build`.

## Rust workspace rules

- Edition 2024, resolver 3. Workspace lints live in the root `Cargo.toml`; members opt in with `[lints] workspace = true`.
- `unwrap_used`, `expect_used`, `panic`, `todo`, `unimplemented`, `dbg_macro`, `print_stdout` and `print_stderr` are `deny`, and `rust_2018_idioms` is `deny` here. The only sanctioned escape hatch is `#[expect(lint, reason = "...")]`; `bin/cli-app` still carries a crate-level `#![allow(clippy::print_stdout)]`, which contradicts the `allow_attributes = "deny"` policy — replace it when the real crate lands.
- TOML is formatted with `taplo` and `.taplo.toml` (dependency keys are reordered, `package` keys are not); do not introduce `cargo sort`, which CI does not install.
- There is no `rust-toolchain.toml`: CI installs nightly, so use `cargo +nightly fmt` and `cargo +nightly clippy` exactly as the Justfile does. There is no `.cargo/config.toml`, so no `rustc-wrapper` has to be cleared.
- Profiles are tuned for iteration: `[profile.dev] opt-level = 1` with `[profile.dev.package."*"] opt-level = 3` so dependencies stay optimized while the workspace itself compiles fast. Keep both.
- Never hand-type dependency versions. Shared crates go into root `[workspace.dependencies]` and members reference them with `workspace = true`.

## Dependency choices

- gRPC server: `tonic`; the vLLM backend is reached over HTTP with `hpx` (rustls) — never `reqwest`.
- Errors: `thiserror` in the library crates, `eyre` in the binary. Concrete error types through `?`; never string errors.
- Observability: `tracing` plus `tracing-subscriber`; metrics and traces are not part of this workspace yet.
- Config: `config` crate with TOML files, as `docs/design.md` describes for `bin/vllm-proxy/config.rs`.
- Shared state: the model-info cache is `ArcSwap`; never a `RwLock<HashMap<...>>` on a request path.
- The root `[workspace.dependencies]` already lists `tokio`, `serde`, `config`, `eyre`, `tracing` and `tracing-subscriber` for the product crates; use them instead of adding a second HTTP or async runtime.

## Code conventions

- The proxy is a pure translation layer: it never inspects or rewrites token representations, it only translates between the gRPC `VllmEngine` service and the vLLM OpenAI-compatible API.
- `Generate` is server-streaming: translate the vLLM SSE stream into gRPC server-streaming responses and forward token ids in real time; the SSE parser belongs in `backend/streaming.rs`.
- Long-running requests use the RAII request guard and the `CancellationToken` abort path described in `docs/design.md` so that a dropped client cancels the upstream HTTP call.
- `proptest` properties live next to the crate logic they exercise and run in the ordinary `cargo test` loop; example-based unit tests stay the default inner loop.
- Every public item needs a doc comment: `missing_docs` is `warn` at the workspace level, and `missing_debug_implementations` is `warn` too.
