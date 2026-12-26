# acp-bridge

A lightweight ACP bridge with three selectable transports: relay ACP over
**stdio** or over a **WebSocket server** (with optional TLS) to any agent's
ACP HTTP/SSE backend — or serve the **HTTP/SSE endpoint** yourself in front of
a local ACP agent process speaking stdio.

## Purpose

Some agents expose their ACP (Agent Client Protocol) backend over HTTP/SSE
only, while many editors (Zed, VSCode) expect agents to communicate over
stdio, and web front-ends and remote agents need a network transport. This
bridge translates between transports, with the direction chosen on the
command line:

- `stdio` — newline-delimited JSON over stdin/stdout → HTTP/SSE backend
  (the transport editors like Zed expect)
- `websocket` — a `ws://` or `wss://` server → HTTP/SSE backend; each
  connection is an independent bridge session (remote/browser clients)
- `http` — a `POST`/`GET`/`DELETE` HTTP/SSE endpoint on `/acp` → a spawned
  ACP agent process over stdio (serve stdio-only agents over the network,
  or compose two bridges)

## Architecture

```
┌─────────────┐   stdio (NDJSON)    ┌──────────────────────┐
│  ACP Client │ ◄─────────────────► │  acp-bridge │─┐
│   (e.g. Zed)│                     │  modes stdio/ws:      │ │ HTTP/SSE
├─────────────┤  ws/wss (frames)    │  client msg → POST    │ ▼
│  ACP Client │ ◄─────────────────► │  SSE      → client    │ ┌──────────────────┐
│  (remote)   │                     └──────────────────────┘ │ ACP HTTP/SSE     │
├─────────────┤  HTTP/SSE (/acp)    ┌──────────────────────┐ │ backend          │
│  ACP Client │ ◄─────────────────► │  mode http: serves    │─┤ (/acp)           │
│ (HTTP/SSE)  │                     │  /acp; agent ← stdio  │ └──────────────────┘
└─────────────┘                     └──────────┬───────────┘
                                               │ stdio (NDJSON)
                                               ▼
                                    ┌──────────────────────┐
                                    │  ACP agent process   │
                                    └──────────────────────┘
```

A health/metrics HTTP server runs on a dedicated port (default 9090) exposing
`/healthz`, `/readyz`, `/startupz`, and `/metrics`.

## Usage

### 1. Start the ACP HTTP/SSE backend

```sh
my-acp-agent serve --acp-http 127.0.0.1:3000
```

Any agent exposing the ACP HTTP/SSE transport works; the bridge is
transport-generic. The default backend endpoint is `127.0.0.1:3000`.

### 2. Configure your editor to use the bridge

In Zed's ACP configuration, add an agent that launches the bridge in
`stdio` mode:

```json
{
  "agent_servers": {
    "My ACP Agent": {
      "command": "acp-bridge",
      "args": ["stdio", "--url", "http://127.0.0.1:3000"]
    }
  }
}
```

### 3. The bridge handles the rest

- Reads ACP JSON-RPC messages from stdin (newline-delimited JSON), from each
  WebSocket connection (one message per text frame), or from HTTP POSTs to
  `/acp` (`http` mode)
- Forwards them to the backend's HTTP/SSE endpoint (or, in `http` mode, to
  the spawned agent's stdin)
- Reads SSE responses and notifications from the server (or, in `http` mode,
  from the agent's stdout)
- Writes them back to stdout / the WebSocket / the SSE streams as
  newline-delimited JSON
- Logs go to a log file, never stdout (never interferes with the protocol)

## WebSocket bridge mode

Start the bridge as a WebSocket server instead of a stdio proxy:

```sh
acp-bridge websocket --url http://127.0.0.1:3000 --listen 0.0.0.0:8080
```

Clients connect to `ws://host:8080/<any-path>` and exchange ACP JSON-RPC
messages as WebSocket **text frames** (a frame may also contain several
newline-separated messages, like NDJSON). Each connection is a fully
independent bridge session with its own `initialize` handshake, SSE streams,
and backend `DELETE` teardown — so multiple clients can share one bridge.

### TLS (`wss://`)

Provide a PEM server certificate and key (always together) to serve `wss://`:

```sh
acp-bridge websocket \
  --url http://agent.internal:3000 \
  --listen 0.0.0.0:8443 \
  --tls-cert /etc/pki/ws-server.pem \
  --tls-key /etc/pki/ws-server-key.pem
```

Without `--tls-cert`/`--tls-key` the listener is plain `ws://`. The WebSocket
server authenticates itself to clients; client certificates are not
requested. The backend connection keeps its own, independent TLS/mTLS options
(`--url https://…`, `--tls-*`, see below).

## HTTP/SSE bridge mode

The `http` mode inverts the direction: instead of consuming an HTTP/SSE
backend, the bridge **serves** the ACP HTTP/SSE endpoint (`/acp`) and speaks
NDJSON over stdio to a locally spawned ACP agent process:

```sh
acp-bridge http --listen 0.0.0.0:8080 --command my-acp-agent --arg --acp-stdio
```

- Each `initialize` POST (`/acp`, no `acp-connection-id` header) spawns a new
  agent process; the agent's reply is returned as the HTTP response body plus
  a generated `acp-connection-id` header.
- Follow-up POSTs are written to the agent's stdin and answered `202`;
  everything the agent writes to stdout arrives on `GET` SSE streams —
  connection-scoped (`acp-connection-id`) or session-scoped (add
  `acp-session-id`). A per-sink backlog means messages published before a
  stream attached are still delivered.
- `DELETE` — or the agent process exiting — kills the process and ends its
  streams.
- The listener is plaintext HTTP (no TLS here); keep it loopback-only or
  front it with a TLS terminator.

The served contract is exactly what the `stdio`/`websocket` modes expect from
a backend, so bridges compose — e.g. expose a stdio-only agent to an editor
on another machine:

```sh
# machine A: serve a stdio agent over HTTP/SSE
acp-bridge http --listen 0.0.0.0:8080 --command my-acp-agent

# machine B: editor-side stdio bridge pointed at machine A
acp-bridge stdio --url http://machine-a:8080
```

## Configuration

Configuration is resolved with the following precedence (highest first):

1. CLI arguments
2. Environment variables
3. TOML config file (default: `config.toml` in the current directory)

Copy `config.toml.example` to `config.toml` and fill in the values:

```sh
cp config.toml.example config.toml
```

### CLI Options

The bridge transport is a mandatory subcommand: `stdio`, `websocket`
(alias `ws`), or `http` (alias `http-sse`). The shared options below are
global and may appear before or after the subcommand.

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `stdio` / `websocket` / `http` | | | **Subcommand**: client-facing transport to start |
| `--url`, `-u` | `ACP_URL` | `http://127.0.0.1:3000` | URL of the ACP HTTP/SSE backend endpoint |
| `--log-level`, `-l` | `ACP_LOG_LEVEL` | `info` | Log level (trace, debug, info, warn, error) |
| `--log-file` | `ACP_LOG_FILE` | `$XDG_STATE_HOME/acp-bridge/bridge.log` | Log file path; use `stderr` for stderr |
| `--config` | `ACP_CONFIG` | `config.toml` | Path to the TOML config file |
| `--metrics-port` | `ACP_METRICS_PORT` | `9090` | Port for health/metrics HTTP server |
| `--no-metrics` | `ACP_NO_METRICS` | `false` | Disable the health/metrics server |
| `--otlp-endpoint` | `ACP_OTLP_ENDPOINT` | unset (traces local) | OTLP/HTTP endpoint for trace export |
| `--tls-ca-cert` | `ACP_TLS_CA_CERT` | unset | PEM CA bundle trusted in addition to system roots (private PKI, backend connection) |
| `--tls-client-cert` | `ACP_TLS_CLIENT_CERT` | unset | PEM client certificate chain for mTLS (backend connection) |
| `--tls-client-key` | `ACP_TLS_CLIENT_KEY` | unset | PEM private key for the mTLS client certificate |
| `--help`, `-h` | | | Show help |
| `--version`, `-V` | | | Show version |

Options of the `websocket` subcommand:

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--listen` | `ACP_WS_LISTEN` | `127.0.0.1:8080` | Address (host:port) for the WebSocket server |
| `--tls-cert` | `ACP_WS_TLS_CERT` | unset | PEM server certificate for `wss://` (with `--tls-key`) |
| `--tls-key` | `ACP_WS_TLS_KEY` | unset | PEM private key for the `wss://` server certificate |

Options of the `http` subcommand:

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--listen` | `ACP_HTTP_LISTEN` | `127.0.0.1:8080` | Address (host:port) for the HTTP/SSE endpoint (path `/acp`) |
| `--command` | `ACP_AGENT_COMMAND` | — (required) | Command that starts the ACP agent speaking stdio |
| `--arg` | `ACP_AGENT_ARGS` | empty | Agent argument (repeatable; env value is space-separated) |

### TLS and mTLS for the ACP endpoint

The connection from the bridge to the ACP HTTP/SSE backend supports
TLS and mutual TLS, so the backend can be exposed on a network without token
authentication:

- **`https://` URLs** work out of the box — the backend certificate is verified
  against the system trust roots.
- **Private PKI**: `--tls-ca-cert /etc/pki/acme-ca.pem` trusts an additional
  PEM CA bundle on top of the system roots.
- **mTLS**: `--tls-client-cert` + `--tls-client-key` (both required together)
  present a PEM client certificate and key to the backend — certificate-based
  client authentication.

```sh
acp-bridge stdio \
  --url https://agent.internal:3000 \
  --tls-ca-cert /etc/pki/acme-ca.pem \
  --tls-client-cert /etc/pki/bridge-client.pem \
  --tls-client-key /etc/pki/bridge-client-key.pem
```

Plain `http://` keeps working unchanged when no TLS option is set. The
health/metrics server on the metrics port stays plain HTTP (it is meant for
local/Kubernetes probes); protect it with network policy, not TLS.

## Health & Metrics

The bridge serves a lightweight HTTP server on the metrics port (default 9090):

| Endpoint | Description |
|----------|-------------|
| `GET /healthz` | Liveness — 200 while the process is up, never checks dependencies |
| `GET /readyz` | Readiness — 200 once an `initialize` handshake succeeded (backend reachable / agent started), 503 otherwise |
| `GET /startupz` | Startup probe — 200 once the bridge finished initializing, 503 otherwise |
| `GET /metrics` | Prometheus metrics (messages processed, POST latency, open SSE streams, open WebSocket connections, running agent processes, SSE events received/sent, errors, health & inbound HTTP requests) |

## Telemetry & shutdown

- Logs are structured JSON (one event per line) written to the log file, or to
  stderr with `--log-file stderr` — never to stdout, which is the ACP protocol
  channel.
- Spans are recorded for every unit of work (stdin processing, initialize,
  POSTs, SSE streams, health/metrics connections) and exported over OTLP/HTTP
  when `--otlp-endpoint` is set; outgoing backend calls carry the W3C
  `traceparent` header. Without an endpoint, traces stay local.
- On SIGTERM/SIGINT the bridge shuts down gracefully: SSE tasks are aborted,
  stdout is flushed, and telemetry exporters are flushed before exit.

## Protocol Details

### Protocol versions (ACP v1 and v2)

The bridge works with ACP clients of either protocol version. Apps speaking
ACP v1 (`protocolVersion: 1`) and apps speaking the v2 draft
(`protocolVersion: 2`) are both supported transparently: the ACP
backend negotiates the version per connection from the `initialize` request,
and the bridge only relies on the parts of the wire format that are identical
in both versions — one JSON-RPC message per line/frame, the `initialize`
method name, `params.sessionId` for session-scoped SSE routing, and the
`acp-connection-id` / `acp-session-id` HTTP headers. The negotiated version
appears in the bridge log (`Negotiated ACP protocol version`).

### HTTP/SSE transport

The bridge implements the ACP HTTP/SSE transport:

1. **Initialize**: The first `initialize` JSON-RPC request is POSTed. The JSON response and `acp-connection-id` header are captured. A connection-level SSE stream (GET) is opened.
2. **Session streams**: When a message references a `sessionId`, a session-level SSE stream (GET with `acp-session-id` header) is opened for that session.
3. **POST messages**: All subsequent client messages are POSTed with the `acp-connection-id` header. The server returns `202 Accepted`; actual responses arrive via SSE.
4. **SSE parsing**: `data:` lines from SSE events are forwarded to the client
   transport as NDJSON lines (stdout, or one WebSocket text frame each).
5. **Shutdown**: On stdin EOF or WebSocket close, a DELETE request closes the
   backend connection.

## Building

```sh
cargo build --release
```

With Nix:

```sh
nix build
```

## Container

```sh
podman build -f Containerfile -t acp-bridge .
```

Multi-arch, one image per architecture (riscv64 has no prebuilt Rust or
distroless image, so that build runs on Debian trixie):

```sh
podman build --platform linux/amd64 -t acp-bridge:amd64 .
podman build --platform linux/arm64 -t acp-bridge:arm64 .
podman build --platform linux/riscv64 \
  --build-arg BUILDER_BASE=docker.io/library/debian:trixie-slim \
  --build-arg RUNTIME_BASE=docker.io/library/debian:trixie-slim \
  -t acp-bridge:riscv64 .
```

## Kubernetes (Helm)

One chart per service lives in `deploy/acp-bridge/chart/`:

```sh
helm install acp-bridge deploy/acp-bridge/chart \
  --set env.ACP_URL=http://acp-backend:3000
```

- Image defaults to `ghcr.io/damfle/acp-bridge:<appVersion>` (the multi-arch
  manifest list); override with `image.tag`
- The `config` value is the mounted `config.toml` (mirrors
  `config.toml.example`); `env` values override it per precedence
- `existingSecret` injects an existing Secret's keys as env vars (e.g.
  `ACP_TLS_CLIENT_KEY`); `pkiSecret` mounts an existing PEM Secret at
  `/etc/acp-bridge/pki` for TLS/mTLS — secrets never live in chart values
- Liveness `/healthz`, readiness `/readyz`, startup `/startupz` probes on
  port 9090, Prometheus scrape annotations, non-root with a read-only root
  filesystem, resource requests/limits set

## Releases

CI (`.github/workflows/ci.yml`) runs on x86_64 only: fmt, clippy, tests, then
a release build. When all gates pass on `main`, CI pushes an annotated
`vX.Y.Z` tag (version from `Cargo.toml`) using a custom PAT — the
`RELEASE_PAT` repository secret. The PAT push triggers the `cd` workflow
automatically (a `GITHUB_TOKEN` push would not); `cd` can also be triggered
manually via *Run workflow* (`workflow_dispatch`). Both workflows use the
same `RELEASE_PAT` secret — it needs contents: write (tags, releases) and
packages: write (ghcr.io); a classic PAT with the `repo` scope covers both.

On that tag, `cd` (`.github/workflows/cd.yml`):

- builds the binary for all three targets (`x86_64`, `aarch64`, `riscv64gc`
  unknown-linux-gnu) inside per-arch containers (qemu-user emulation — no
  host cross-compilation) and attaches them as
  `acp-bridge_<version>_<triple>.tar.gz` plus `SHA256SUMS` to the
  GitHub Release
- packages those same binaries into one image per arch (no second compile)
  and pushes them to `ghcr.io/damfle/acp-bridge:<tag>-<arch>`,
  plus a multi-arch manifest list at `:<tag>` and `:latest`

```sh
podman pull ghcr.io/damfle/acp-bridge:latest         # manifest list, native arch
podman pull ghcr.io/damfle/acp-bridge:v0.1.1-riscv64  # specific arch
```

## License

ISC
