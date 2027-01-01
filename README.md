# acp-bridge

A lightweight, transparent ACP bridge: it lets an editor that speaks ACP over
**stdio** (Zed, VSCode, …) talk to an ACP server that speaks the ACP
**WebSocket transport** (`ws://` or `wss://`).

```
┌──────────────┐   stdio (NDJSON)    ┌────────────┐   WebSocket (text frames)   ┌──────────────┐
│  ACP Client  │ ◄─────────────────► │ acp-bridge │ ◄─────────────────────────► │  ACP Server  │
│  (e.g. Zed)  │                     │            │                             │   (/acp)     │
└──────────────┘                     └────────────┘                             └──────────────┘
```

Each non-blank stdin line is forwarded as one WebSocket **text frame**; each
incoming text frame is written to stdout as one NDJSON line. The bridge never
inspects, modifies, or reorders messages — the `initialize` handshake, session
lifecycle, and protocol-version negotiation are end-to-end between the client
and the server, so clients of any ACP version work unchanged. Binary frames
are ignored, per the transport spec.

The framing follows the ACP WebSocket transport RFD: one JSON-RPC message per
text frame on the same `/acp` endpoint as the HTTP transport.
<https://agentclientprotocol.com/rfds/streamable-http-websocket-transport>

## Usage

```sh
acp-bridge --url ws://127.0.0.1:8080/acp
acp-bridge --url wss://agent.internal:8443/acp --tls-ca-cert /etc/pki/ca.pem
```

Configure your editor to launch the bridge as the agent command. In Zed:

```json
{
  "agent_servers": {
    "My ACP Agent": {
      "command": "acp-bridge",
      "args": ["--url", "wss://agent.internal:8443/acp"]
    }
  }
}
```

The bridge then runs as a stdio subprocess of the editor: JSON-RPC messages
the editor writes to its stdin go to the server over the WebSocket, and
server messages come back on the bridge's stdout. Logs go to a log file (or
stderr with `--log-file stderr`), never stdout — stdout is the protocol
channel.

### Shutdown

stdin EOF (the editor closed the agent), a server close frame, SIGTERM, or
SIGINT all end the bridge. When the client side goes away first, a WebSocket
close frame is sent before exit; telemetry exporters are flushed in all
cases.

## Configuration

Configuration is resolved with the following precedence (highest first):

1. CLI arguments
2. Environment variables
3. TOML config file (default: `config.toml` in the current directory)

Copy `config.toml.example` to `config.toml` and fill in the values:

```sh
cp config.toml.example config.toml
```

| Flag | Env Var | Default | Description |
|------|---------|---------|-------------|
| `--url`, `-u` | `ACP_URL` | — (required) | ACP server WebSocket endpoint, `ws://` or `wss://` (e.g. `ws://127.0.0.1:8080/acp`) |
| `--log-level`, `-l` | `ACP_LOG_LEVEL` | `info` | Log level (trace, debug, info, warn, error) |
| `--log-file` | `ACP_LOG_FILE` | `$XDG_STATE_HOME/acp-bridge/bridge.log` | Log file path; use `stderr` for stderr |
| `--config` | `ACP_CONFIG` | `config.toml` | Path to the TOML config file |
| `--otlp-endpoint` | `ACP_OTLP_ENDPOINT` | unset (telemetry local) | OTLP/HTTP endpoint for trace, metric, and log export (`http://` or `https://`) |
| `--tls-ca-cert` | `ACP_TLS_CA_CERT` | unset | PEM CA bundle trusted in addition to the webpki (Mozilla) roots |
| `--help`, `-h` | | | Show help |
| `--version`, `-V` | | | Show version |

## TLS

- **`wss://` URLs** work out of the box — the server certificate is verified
  against the webpki (Mozilla) root store.
- **Private PKI**: `--tls-ca-cert /etc/pki/acme-ca.pem` trusts an additional
  PEM CA bundle on top of those roots.

There is no mTLS (client-certificate) support. Authentication, when the
server requires it, is layered on top of the transport — HTTP headers, query
parameters, or WebSocket subprotocols — and passes through the bridge
untouched; put credentials in the URL or configure them on the client side.

One known limitation, per the transport RFD: clients are expected to store
and return cookies for sticky-session affinity across *reconnections*. This
bridge is a one-shot stdio subprocess — it opens one connection and never
reconnects — so cookie-based affinity only matters to clients that reconnect
themselves (the editor restarting the bridge process).

## Telemetry

- Local logs are structured JSON (one event per line) written to the log
  file, or to stderr with `--log-file stderr` — never to stdout. The log
  level comes only from `--log-level` / `ACP_LOG_LEVEL` / `log_level`
  (CLI > env > file); the `RUST_LOG` environment variable is deliberately
  not read, so it cannot override the configured level.
- When `--otlp-endpoint` is set, **all three signals are exported over
  OTLP/HTTP only**: traces to `<endpoint>/v1/traces`, metrics to
  `<endpoint>/v1/metrics` (message/error counters:
  `acp.bridge.messages.to_server`, `acp.bridge.messages.to_client`,
  `acp.bridge.errors`), and logs to `<endpoint>/v1/logs` (tracing events
  bridged into OTel logs). There is no health or metrics HTTP endpoint.
- The endpoint may be `http://` or `https://`; HTTPS is verified against
  the OS trust store. Without an endpoint, exporters stay local and the
  metric instruments are no-ops. Note: the OTLP HTTP client loads the OS
  trust store when it is built (even for `http://` endpoints), so a system
  without any CA bundle (e.g. a scratch container) cannot initialize the
  exporter — install a CA bundle or leave `--otlp-endpoint` unset there.

## Building

```sh
cargo build --release
```

With Nix:

```sh
nix build
nix run -- --url ws://127.0.0.1:8080/acp
```

## License

ISC
