# VllmEngine gRPC Proxy Server — Design Document

## 1. Overview

This document describes the design of a Rust gRPC server that implements the `VllmEngine` protocol (defined in `proto/vllm_engine.proto`) by proxying requests to a vLLM OpenAI-compatible HTTP backend.

The server acts as a translation layer between the SMG (Serving Mesh Gateway) router, which communicates via gRPC with the `VllmEngine` protocol, and a vLLM instance that exposes the standard OpenAI-compatible HTTP API (e.g., `/v1/completions`, `/v1/embeddings`, `/v1/models`).

### Reference

- Protocol: `proto/vllm_engine.proto`
- Reference implementation (Go, embedding-only): [vllm_grpc_wrapserver](https://github.com/lr00rl/vllm_grpc_wrapserver)

### Key Design Principles

1. **Pure data passthrough**: The proxy never touches token representations — inputs pass through as-is, outputs extract token IDs from vLLM's logprobs.
2. **Streaming translation**: Convert HTTP SSE streams to gRPC server-streaming responses with real-time token ID forwarding.
3. **Model info caching**: Fetch and cache model metadata from vLLM's `/v1/models` endpoint to serve `GetModelInfo` calls.
4. **Observability**: Full `tracing` integration with structured logging and metrics.
5. **Graceful lifecycle**: RAII-based request tracking, CancellationToken abort propagation, and graceful shutdown.

---

## 2. Architecture

```text
┌─────────┐         gRPC          ┌──────────────┐       HTTP/JSON       ┌─────────┐
│   SMG   │ ◄──────────────────► │ Rust Proxy   │ ◄──────────────────► │  vLLM   │
│ (Router)│  VllmEngine Protocol  │ (this crate) │  OpenAI Compat API   │ (Python) │
└─────────┘                       └──────────────┘                      └─────────┘
```

### Component Decomposition

```text
bin/vllm-proxy/
├── main.rs                  # Entry point: config loading, server bootstrap
├── config.rs                # Configuration structs and loading

crates/vllm-proxy/
├── lib.rs                   # Crate root, re-exports
├── server.rs                # gRPC server setup (tonic)
├── handler.rs               # VllmEngine trait implementation + RAII RequestGuard
├── backend/
│   ├── mod.rs               # Backend module root
│   ├── client.rs            # HTTP client wrapper (hpx)
│   ├── types.rs             # OpenAI-compatible request/response types
│   ├── streaming.rs         # SSE stream parser → async stream
│   └── model_info.rs        # Model metadata fetcher/cache (ArcSwap)
└── error.rs                 # Error types (thiserror)
```

---

## 3. Service Implementation Mapping

### 3.1 `Generate` (Server Streaming)

**Proto**: `rpc Generate(GenerateRequest) returns (stream GenerateResponse)`

**Flow**:

1. Receive `GenerateRequest`.
2. Extract prompt:
   - If `text` field: use directly.
   - If `tokenized` (input_ids): **pass directly as JSON array** to vLLM (see P0-2 below).
3. Extract `SamplingParams` and map to OpenAI-compatible JSON body:
   - `temperature`, `top_p`, `top_k`, `frequency_penalty`, `presence_penalty`, `repetition_penalty`
   - `max_tokens`, `min_tokens`
   - `stop`, `stop_token_ids`
   - `logprobs` = 1 (required to get token IDs in SSE response — see P0-1 below)
   - `seed`, `n`
   - `json_schema` / `regex` / `grammar` → `guided_json` / `guided_regex` / `guided_grammar`
4. POST to `{backend_url}/v1/completions` with `stream: true`.
5. Parse SSE stream:
   - Each SSE `data:` line contains a JSON chunk with `choices[].text` **and** `choices[].logprobs.token_ids`.
   - Extract `token_ids` directly from the logprobs field — **never re-tokenize text chunks**.
6. Send `GenerateResponse { chunk: GenerateStreamChunk }` with extracted `token_ids` for each SSE event.
7. On `[DONE]`, send final `GenerateResponse { complete: GenerateComplete }`.

**P0-1: Token ID Extraction from vLLM (NOT local re-tokenization)**

> ⚠️ **Critical**: Subword tokenization (BPE/SentencePiece) is context-dependent and **locally non-additive**. Tokenizing individual text chunks independently produces incorrect token IDs that diverge from vLLM's actual output.

**Correct approach — Extract token IDs from vLLM's HTTP response**:

Set `logprobs: 1` (or `top_logprobs: 1`) in the request to vLLM. The SSE response will include:

```json
{
  "choices": [{
    "text": "app",
    "logprobs": {
      "tokens": ["app"],
      "token_logprobs": [-0.5],
      "top_logprobs": [{"app": -0.5}],
      "token_ids": [100]    // ← Actual token ID from vLLM
    }
  }]
}
```

The proxy extracts `token_ids` from each SSE chunk and forwards them directly to SMG:

```rust
// In the SSE processing loop:
if let Some(logprobs) = &choice.logprobs {
    if let Some(ref token_ids) = logprobs.token_ids {
        chunk.token_ids = token_ids.clone();
    }
}

// Check cancellation before sending
if cancel_token.is_cancelled() {
    tracing::info!(request_id, "request cancelled during streaming");
    break;
}

if tx.send(response).await.is_err() {
    // Client disconnected
    break;
}
```

**Why this is correct**:

- Token IDs come directly from vLLM's internal tokenizer — 100% accurate.
- No re-tokenization overhead.
- SMG receives exact token IDs for TPOT calculation and KV cache management.

**P0-2: Input IDs — Direct Passthrough (No Detokenization)**

vLLM's `/v1/completions` API natively accepts token ID arrays in the `prompt` field:

```json
{"prompt": [1, 2, 3, 4, 5], "model": "...", "stream": true, ...}
```

If SMG sends `tokenized: TokenizedInput { input_ids: [1, 2, 3] }`, the proxy **directly serializes the array** to JSON — no detokenization needed.

```rust
let prompt_json = match &request.input {
    Some(generate_request::Input::Text(text)) => json!(text),
    Some(generate_request::Input::Tokenized(tok)) => json!(tok.input_ids),
    None => return Err(ProxyError::InvalidRequest("no input provided".into())),
};
```

**Why this is correct**:

- `encode(decode(ids)) != ids` in general (special tokens, invisible characters, BPE edge cases).
- Eliminates tokenizer initialization entirely for input handling.
- Zero overhead, 100% precision.

**Guided Decoding (Structured Outputs)**

vLLM's guided decoding parameter names vary across versions. Use a version-agnostic adapter:

```rust
fn map_constraint(constraint: &Option<generate_request::Constraint>) -> serde_json::Value {
    match constraint {
        Some(Constraint::JsonSchema(schema)) => json!({ "guided_json": schema }),
        Some(Constraint::Regex(pattern)) => json!({ "guided_regex": pattern }),
        Some(Constraint::Grammar(grammar)) => json!({ "guided_grammar": grammar }),
        Some(Constraint::JsonObject(true)) => json!({ "response_format": {"type": "json_object"} }),
        Some(Constraint::Choice(c)) => json!({ "guided_choice": c.choices }),
        _ => json!({}),
    }
}
```

**Non-streaming case** (`stream: false` in request): POST with `stream: false`, receive full JSON response, populate `GenerateComplete` with all output tokens.

### 3.2 `Embed`

**Proto**: `rpc Embed(EmbedRequest) returns (EmbedResponse)`

**Flow**:

1. Receive `EmbedRequest` with `TokenizedInput`.
2. Pass `input_ids` directly as JSON array to vLLM:

   ```json
   { "model": "<model_name>", "input": [1, 2, 3, ...] }
   ```

   (vLLM's `/v1/embeddings` API natively accepts token ID arrays.)
3. Parse response, extract embedding vector and token counts.
4. Return `EmbedResponse { embedding, prompt_tokens, embedding_dim }`.

**Note**: No detokenization needed. vLLM handles tokenization internally.

### 3.3 `HealthCheck`

**Proto**: `rpc HealthCheck(HealthCheckRequest) returns (HealthCheckResponse)`

**Flow**:

1. GET `{backend_url}/health` or `GET {backend_url}/v1/models`.
2. If 200 OK → `HealthCheckResponse { healthy: true }`.
3. If error → `HealthCheckResponse { healthy: false, message: "<error>" }`.

### 3.4 `Abort`

**Proto**: `rpc Abort(AbortRequest) returns (AbortResponse)`

**P0-3: RAII Drop Guard for DashMap Cleanup**

Every in-flight request is tracked in `DashMap<String, CancellationToken>`. **Crucially, entries must be removed on normal completion, not just on Abort** — otherwise the map grows unboundedly, causing OOM.

Use a RAII `RequestGuard` that inserts on creation and removes on drop:

```rust
struct RequestGuard {
    request_id: String,
    in_flight: Arc<DashMap<String, CancellationToken>>,
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.in_flight.remove(&self.request_id);
    }
}

// In the handler:
let cancel_token = CancellationToken::new();
in_flight.insert(request_id.clone(), cancel_token.clone());
let _guard = RequestGuard {
    request_id: request_id.clone(),
    in_flight: in_flight.clone(),
};
// _guard is dropped when the handler task exits (normal, error, or abort)
```

**Abort RPC**:

1. When `Abort` is called, look up each `request_id` in `DashMap`.
2. Invoke `token.cancel()`. The `DashMap` entry is cleaned up when the handler task exits via `RequestGuard::drop`.

**P0-4: Full-Lifecycle Cancellation**

The cancellation token must be checked **throughout the entire request lifecycle**, including SSE streaming. The old design only checked cancellation in `http_client.send()`, which returns after headers — missing the streaming body phase.

```rust
// Full lifecycle wrapped in a Future:
async fn handle_generate_with_cancel(
    cancel_token: CancellationToken,
    request: GenerateRequest,
    client: &BackendClient,
    tx: mpsc::Sender<GenerateResponse>,
) -> Result<(), ProxyError> {
    // Phase 1: Build and send HTTP request
    let http_request = client.build_request(request)?;
    let response = tokio::select! {
        result = client.send(http_request) => result?,
        _ = cancel_token.cancelled() => {
            return Err(ProxyError::RequestAborted { request_id });
        }
    };

    // Phase 2: Stream SSE (cancellation checked in loop)
    let mut stream = parse_sse_stream(response);
    while let Some(chunk) = tokio::select! {
        result = stream.next() => result,
        _ = cancel_token.cancelled() => {
            tracing::info!(request_id, "cancelled during streaming");
            return Err(ProxyError::RequestAborted { request_id });
        }
    } {
        let response = map_chunk_to_proto(chunk)?;
        if tx.send(response).await.is_err() {
            // P1-7: Client disconnected — stop reading SSE, release connection
            tracing::info!(request_id, "client disconnected");
            break;
        }
    }

    Ok(())
}
```

**P1-7: gRPC Stream Disconnect Handling**

When `tx.send()` returns `Err`, the gRPC client has disconnected. The handler must:

1. Stop reading SSE from the backend (break the loop).
2. Let the `RequestGuard` drop, removing the entry from `DashMap`.
3. The HTTP connection is released back to the pool automatically.

### 3.5 `GetModelInfo`

**Proto**: `rpc GetModelInfo(GetModelInfoRequest) returns (GetModelInfoResponse)`

**Flow**:

1. On startup (or first call), fetch model info:
   - GET `{backend_url}/v1/models` → model list with context length.
   - GET `{backend_url}/config` (if available) → tokenizer config, vocab size.
   - Or: Initialize a Python/HTTP bridge to call `transformers.AutoTokenizer.from_pretrained(...)` metadata.
2. Cache the result in an `ArcSwap<GetModelInfoResponse>`.
3. Return cached `GetModelInfoResponse` on each call.

**Fields mapping**:

| Proto field | Source |
|---|---|
| `model_path` | Model name from `/v1/models` |
| `is_generation` | `true` (assume generation model; could check model architecture) |
| `max_context_length` | From `/v1/models` → `max_model_len` or config |
| `vocab_size` | From tokenizer config or model config |
| `supports_vision` | Check model architecture for multimodal support |
| `served_model_name` | From `/v1/models` |
| `tokenizer_path` | Model name (vLLM uses same path) |
| `model_type` | From model config |
| `architectures` | From model config |
| `eos_token_ids` | From tokenizer config |
| `pad_token_id` | From tokenizer config |
| `bos_token_id` | From tokenizer config |
| `max_req_input_len` | `max_context_length` (approximate) |

### 3.6 `GetServerInfo`

**Proto**: `rpc GetServerInfo(GetServerInfoRequest) returns (GetServerInfoResponse)`

**Flow**:

1. Return proxy's own state:
   - `active_requests`: `in_flight.len()` (from DashMap, single source of truth).
   - `is_paused`: `false` (proxy doesn't pause).
   - `uptime_seconds`: Time since proxy started.
   - `server_type`: `"vllm-grpc-proxy"`.
   - `kv_connector`, `kv_role`: Empty strings (proxy doesn't participate in KV transfer; note in code comments that this node cannot be a Mooncake transfer source/target).

### 3.7 `GetTokenizer` (Stub)

**Proto**: `rpc GetTokenizer(GetTokenizerRequest) returns (stream GetTokenizerChunk)`

**Flow**:

1. This is for remote tokenizer construction by SMG.
2. The proxy should return the tokenizer files (e.g., `tokenizer.json`, `tokenizer_config.json`) from the model directory.
3. **Implementation**: If the proxy has access to the model files, stream them. Otherwise, return `Unimplemented` status.
4. Initial implementation: Return `Unimplemented` with a clear error message.

### 3.8 `SubscribeKvEvents` (Stub)

**Proto**: `rpc SubscribeKvEvents(SubscribeKvEventsRequest) returns (stream KvEventBatch)`

**Flow**:

1. This is for KV cache event streaming (Mooncake PD disaggregation).
2. The proxy doesn't manage KV cache; this is vLLM's responsibility.
3. **Implementation**: Return `Unimplemented` or an empty stream.
4. Initial implementation: Return `Unimplemented`.

---

## 4. Tokenization — Pure Data Passthrough

> ⚠️ **Design Revision**: The proxy does NOT perform any tokenization or detokenization. It is a pure data passthrough layer.

### Why No Local Tokenizer

The original design proposed loading a local `tokenizers` crate to decode/encode tokens. This was rejected for the following critical reasons:

1. **Input passthrough**: vLLM's `/v1/completions` and `/v1/embeddings` APIs natively accept token ID arrays (`"prompt": [1, 2, 3]`). Detokenizing to text and re-encoding is lossy (`encode(decode(ids)) != ids`).

2. **Output token extraction**: vLLM returns actual token IDs in `logprobs.token_ids` when `logprobs: 1` is set. Re-tokenizing text chunks is mathematically incorrect (BPE is context-dependent and locally non-additive).

3. **Performance**: Eliminating tokenizer initialization saves ~100ms startup and removes all encode/decode overhead.

### How It Works

**Input**:

- `text` field → pass directly as JSON string: `{"prompt": "Hello world", ...}`
- `tokenized.input_ids` → pass directly as JSON array: `{"prompt": [1, 2, 3], ...}`

**Output**:

- Set `logprobs: 1` in the request to vLLM.
- Extract `token_ids` from `choices[].logprobs.token_ids` in each SSE chunk.
- Forward token IDs directly to SMG in `GenerateStreamChunk.token_ids`.

**Result**: Zero tokenization mismatch. The proxy never touches token representations.

---

## 5. HTTP Backend Client

### Library

Use `hpx` (preferred per AGENTS.md) with `rustls` TLS support.

### SSE Stream Parsing

The OpenAI streaming response format:

```text
data: {"id":"...","choices":[{"text":" hello","index":0,...}],"usage":null}

data: {"id":"...","choices":[{"text":" world","index":0,...}],"usage":{"prompt_tokens":5,"completion_tokens":2}}

data: [DONE]
```

**Implementation**:

1. Use `tokio::io::AsyncBufReadExt` to read the HTTP response body line by line.
2. Filter lines starting with `data:`.
3. Parse JSON after `data:` prefix.
4. Yield parsed chunks as a `Stream<Item = Result<StreamChunk, Error>>`.
5. Stop on `data: [DONE]`.

**Rust type**: Wrap in `tokio_stream::wrappers::ReceiverStream` or implement `futures::Stream` manually.

### Request Timeout

- Configurable per-request timeout (default: 120s).
- Use `tokio::time::timeout` around the HTTP call.
- Map timeout errors to gRPC `DEADLINE_EXCEEDED`.

---

## 6. Configuration

```toml
# config.toml

[server]
host = "0.0.0.0"
port = 50051

[backend]
url = "http://localhost:8000"
timeout_seconds = 120
# Max concurrent HTTP connections to vLLM
max_connections = 100
# vLLM version for API compatibility (affects guided decoding params)
vllm_version = "0.6"

[model_info]
# Cache TTL for model info (seconds)
cache_ttl_seconds = 3600

[error_handling]
# Keywords to detect context length exceeded errors (configurable for vLLM version changes)
context_length_keywords = ["context length", "maximum context", "max_seq_len"]

[observability]
log_level = "info"
# OpenTelemetry OTLP endpoint (optional, for distributed tracing)
otlp_endpoint = ""
# Enable Prometheus metrics exporter
metrics_enabled = true
metrics_port = 9090

[shutdown]
# Graceful shutdown timeout — wait for in-flight requests to complete
graceful_timeout_seconds = 30
```

---

## 7. Error Handling

### HTTP → gRPC Status Code Mapping

| HTTP Status | gRPC Code | Notes |
|---|---|---|
| 400 | `INVALID_ARGUMENT` | Bad request (e.g., invalid params) |
| 401 | `UNAUTHENTICATED` | Auth required |
| 403 | `PERMISSION_DENIED` | Forbidden |
| 404 | `NOT_FOUND` | Model not found |
| 429 | `RESOURCE_EXHAUSTED` | Rate limited |
| 500+ | `INTERNAL` | Backend error |
| Timeout | `DEADLINE_EXCEEDED` | Request timeout |
| Connection error | `UNAVAILABLE` | Backend unreachable |

### P1-8: Context Length Exceeded (Critical for SMG Routing)

When vLLM returns a 400 error for context length overflow, the proxy must extract the specific error so SMG can route to longer-context nodes.

**Robust error detection** — use `type` field and configurable keywords instead of brittle string matching:

```rust
fn parse_vllm_error(status: u16, body: &str, config: &ErrorConfig) -> ProxyError {
    if let Ok(err_resp) = serde_json::from_str::<VllmErrorResponse>(body) {
        // Primary: check error type field (stable across vLLM versions)
        match err_resp.error.error_type.as_deref() {
            Some("ContextLengthExceeded") | Some("BadRequestError") => {
                if config.context_length_keywords.iter().any(|kw| 
                    err_resp.error.message.contains(kw)
                ) {
                    return ProxyError::ContextLengthExceeded {
                        message: err_resp.error.message,
                    };
                }
            }
            _ => {}
        }
    }
    // ... other error types
}
```

**Configurable keywords** in `config.toml`:

```toml
[error_handling]
context_length_keywords = ["context length", "maximum context", "max_seq_len"]
```

This allows SMG operators to update matching keywords when vLLM changes error messages, without recompiling the proxy.

### Error Types (thiserror)

```rust
#[derive(Debug, thiserror::Error)]
pub enum ProxyError {
    #[error("backend unavailable: {0}")]
    BackendUnavailable(#[source] eyre::Report),

    #[error("context length exceeded: {message}")]
    ContextLengthExceeded { message: String },

    #[error("request timeout after {seconds}s")]
    RequestTimeout { seconds: u64 },

    #[error("invalid request: {0}")]
    InvalidRequest(String),

    #[error("request aborted: {request_id}")]
    RequestAborted { request_id: String },
}
```

### Error Propagation

- Library errors: `thiserror` for typed error enums.
- Application errors: `eyre::Report` for rich context and chaining.
- gRPC responses: Convert `ProxyError` → `tonic::Status` with appropriate code and message.

---

## 8. Dependencies

### Core Runtime & gRPC

```toml
tonic = "0.13"           # gRPC framework
prost = "0.14"           # Protobuf runtime
tokio = { version = "1", features = ["full"] }
tokio-stream = "0.1"     # Async stream utilities
tokio-util = { version = "0.7", features = ["sync"] }  # CancellationToken
```

### HTTP Client

```toml
hpx = { version = "2", features = ["rustls-tls"] }  # HTTP client (preferred)
# Fallback if hpx SSE support is insufficient:
# eventsource-client = "0.10"  # Dedicated SSE client
```

### Serialization

```toml
serde = { version = "1", features = ["derive"] }
serde_json = "1"
```

### Concurrency

```toml
dashmap = "6"            # Concurrent hashmap (in-flight request tracking)
```

### Observability

```toml
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["json", "env-filter"] }
tracing-opentelemetry = "0.32"
opentelemetry = "0.31"
opentelemetry-otlp = "0.31"
```

### Error Handling & Config

```toml
eyre = "0.6"             # Application-level error context
thiserror = "2.0"        # Typed error enums
arc-swap = "1.9"         # Lock-free config/model-info cache
config = "0.15"          # Configuration loading (TOML/env)
clap = { version = "4", features = ["derive"] }  # CLI args
uuid = { version = "1", features = ["v4"] }      # Request ID generation
```

### Build Dependencies

```toml
[build-dependencies]
tonic-build = "0.13"     # Proto code generation
```

### Proto Code Generation

Use `tonic-build` in `build.rs`:

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    tonic_build::configure()
        .build_server(true)
        .build_client(false)
        .compile_protos(&["proto/vllm_engine.proto"], &["proto/"])?;
    Ok(())
}
```

### common.proto Handling

`vllm_engine.proto` imports `common.proto` (from the smg project) for `GetTokenizerRequest`, `GetTokenizerChunk`, `SubscribeKvEventsRequest`, and `KvEventBatch`.

**Decision**: Create a minimal `proto/common.proto` stub with the required message types for compilation. These methods are stubs in v1, so the exact structure is flexible. Copy the real `common.proto` from the smg repository when ready for integration testing.

---

## 9. Request Lifecycle (Generate — Streaming)

```text
SMG                    Rust Proxy                vLLM
 │                        │                        │
 │  GenerateRequest       │                        │
 │  (stream=true)         │                        │
 │───────────────────────►│                        │
 │                        │  POST /v1/completions  │
 │                        │  {stream: true,        │
 │                        │   logprobs: 1, ...}    │
 │                        │───────────────────────►│
 │                        │                        │
 │                        │  SSE: data: {          │
 │                        │    "text": "app",      │
 │                        │    "logprobs": {       │
 │                        │      "token_ids": [100]│
 │                        │    }                   │
 │                        │  }                     │
 │                        │◄───────────────────────│
 │  GenerateResponse      │                        │
 │  {chunk: token_ids=    │                        │
 │   [100], text="app"}   │                        │
 │◄───────────────────────│                        │
 │                        │  SSE: data: {          │
 │                        │    "text": "les",      │
 │                        │    "logprobs": {       │
 │                        │      "token_ids": [205]│
 │                        │    }                   │
 │                        │  }                     │
 │                        │◄───────────────────────│
 │  GenerateResponse      │                        │
 │  {chunk: token_ids=    │                        │
 │   [205], text="les"}   │                        │
 │◄───────────────────────│                        │
 │                        │  SSE: data: [DONE]     │
 │                        │◄───────────────────────│
 │                        │                        │
 │  GenerateResponse      │                        │
 │  {complete: output_ids │                        │
 │   =[100,205], ...}     │                        │
 │◄───────────────────────│                        │
 │                        │                        │
```

**Key**: Token IDs come directly from vLLM's `logprobs.token_ids` in each SSE chunk. No additional HTTP calls needed.

---

## 10. Concurrency Model & Lifecycle

### Request Concurrency

- Each incoming gRPC request spawns a `tokio::task`.
- In-flight request map: `Arc<DashMap<String, CancellationToken>>` — single source of truth for active request count and abort support.
- Model info: `ArcSwap<GetModelInfoResponse>` for lock-free reads.
- Backend HTTP client: Shared `hpx::Client` (connection pool).

**P1-6: Unified State Tracking**

Use `DashMap.len()` for active request count instead of a separate `AtomicUsize`. This eliminates data inconsistency between two representations of the same state:

```rust
// Get active request count directly from DashMap
let active_count = in_flight.len();
```

### Graceful Shutdown

**Shutdown sequence**:

```text
1. SIGTERM received
   │
   ▼
2. Stop accepting new gRPC connections
   │
   ▼
3. Wait for in_flight.len() == 0
   │ (with timeout: graceful_timeout_seconds, default 30s)
   │
   ▼
4. If timeout reached:
   │  - Cancel all remaining CancellationTokens
   │  - Log warning: "forced shutdown with N active requests"
   │
   ▼
5. Shutdown complete, exit process
```

**Implementation**:

```rust
async fn graceful_shutdown(
    server_handle: tonic::transport::ServerHandle,
    in_flight: Arc<DashMap<String, CancellationToken>>,
    timeout: Duration,
) {
    server_handle.stop_gracefully(None).await;
    tracing::info!("stopped accepting new gRPC requests");

    let deadline = tokio::time::Instant::now() + timeout;
    while in_flight.len() > 0 {
        if tokio::time::Instant::now() >= deadline {
            let remaining = in_flight.len();
            tracing::warn!(remaining, "graceful shutdown timeout, cancelling remaining requests");
            for entry in in_flight.iter() {
                entry.value().cancel();
            }
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    tracing::info!("graceful shutdown complete");
}
```

---

## 11. Metrics

Expose Prometheus-compatible metrics via a separate HTTP endpoint (default port 9090).

### Key Metrics

| Metric | Type | Labels | Description |
|---|---|---|---|
| `proxy_requests_total` | Counter | `method`, `status` | Total gRPC requests by method and outcome |
| `proxy_request_duration_seconds` | Histogram | `method` | Request latency (gRPC-level) |
| `proxy_active_requests` | Gauge | — | Current in-flight request count (from `DashMap.len()`) |
| `proxy_backend_latency_seconds` | Histogram | `method`, `phase` | Backend HTTP latency (prefill/decode) |
| `proxy_tokens_total` | Counter | `direction` | Total tokens processed (prompt/completion) |
| `proxy_sse_errors_total` | Counter | — | SSE parsing failures (backend crashes) |
| `proxy_queue_time_seconds` | Histogram | — | Time request waited in proxy before forwarding |

### Implementation

Use `opentelemetry` SDK with `opentelemetry-prometheus` exporter. Metrics are recorded in the handler and exported via a separate HTTP server.

```rust
// In handler.rs:
let timer = metrics.request_duration.start_timer();
let result = handle_generate(request).await;
timer.observe_duration();
metrics.requests_total
    .with_label_values(&["Generate", status])
    .inc();
```

---

## 12. Future Enhancements

1. **Multi-backend load balancing**: Route requests across multiple vLLM instances with health-aware selection.
2. **KV event forwarding**: If vLLM exposes KV events via HTTP/SSE, proxy them to SMG for Mooncake PD disaggregation.
3. **`GetTokenizer` implementation**: Stream tokenizer files from model directory when proxy has filesystem access.
4. **TLS for gRPC server**: Support mTLS for secure SMG↔Worker communication.
5. **`eventsource-client` migration**: If `hpx` SSE handling proves insufficient, switch to dedicated `eventsource-client` crate.
6. **Request priority queues**: Implement priority-based request scheduling for multi-tenant scenarios.
