//! Unit tests for configuration resolution.

use super::*;

#[test]
fn test_defaults_when_no_file() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "stdio",
    ]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(cfg.url, "http://127.0.0.1:3000");
    assert_eq!(cfg.log_level, "info");
    assert_eq!(cfg.metrics_port, Some(9090));
    assert_eq!(cfg.otlp_endpoint, None);
    assert_eq!(cfg.mode, BridgeMode::Stdio);
}

#[test]
fn test_cli_overrides_defaults() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "--url",
        "http://example.com:9999",
        "--log-level",
        "debug",
        "--metrics-port",
        "8888",
        "stdio",
    ]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(cfg.url, "http://example.com:9999");
    assert_eq!(cfg.log_level, "debug");
    assert_eq!(cfg.metrics_port, Some(8888));
}

#[test]
fn test_no_metrics_flag() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "--no-metrics",
        "stdio",
    ]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(cfg.metrics_port, None);
}

#[test]
fn test_websocket_defaults() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "websocket",
    ]);
    let cfg = Config::resolve(args).unwrap();
    match &cfg.mode {
        BridgeMode::WebSocket(ws) => {
            assert_eq!(ws.listen, "127.0.0.1:8080");
            assert!(ws.tls.is_none());
        }
        other => panic!("expected websocket mode, got {other:?}"),
    }
}

#[test]
fn test_websocket_cli_options_and_tls_pair() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "websocket",
        "--listen",
        "0.0.0.0:9000",
        "--tls-cert",
        "/p/cert.pem",
        "--tls-key",
        "/p/key.pem",
    ]);
    let cfg = Config::resolve(args).unwrap();
    match &cfg.mode {
        BridgeMode::WebSocket(ws) => {
            assert_eq!(ws.listen, "0.0.0.0:9000");
            let tls = ws.tls.as_ref().expect("tls configured");
            assert_eq!(tls.cert.to_string_lossy(), "/p/cert.pem");
            assert_eq!(tls.key.to_string_lossy(), "/p/key.pem");
        }
        other => panic!("expected websocket mode, got {other:?}"),
    }
}

#[test]
fn test_websocket_tls_half_pair_errors() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "websocket",
        "--tls-cert",
        "/p/cert.pem",
    ]);
    let err = Config::resolve(args).expect_err("cert without key must error");
    assert!(
        matches!(err, Error::WsTlsIdentityIncomplete { .. }),
        "unexpected error: {err}"
    );
}

#[test]
fn test_websocket_toml_section_and_cli_precedence() {
    let dir = std::env::temp_dir().join(format!("acp-test-ws-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"[websocket]
listen = "127.0.0.1:7070"
"#,
    )
    .unwrap();

    // File fills in what the CLI omits…
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        path.to_str().unwrap(),
        "websocket",
    ]);
    let cfg = Config::resolve(args).unwrap();
    match &cfg.mode {
        BridgeMode::WebSocket(ws) => assert_eq!(ws.listen, "127.0.0.1:7070"),
        other => panic!("expected websocket mode, got {other:?}"),
    }

    // …but an explicit CLI value wins.
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        path.to_str().unwrap(),
        "websocket",
        "--listen",
        "127.0.0.1:6060",
    ]);
    let cfg = Config::resolve(args).unwrap();
    match &cfg.mode {
        BridgeMode::WebSocket(ws) => assert_eq!(ws.listen, "127.0.0.1:6060"),
        other => panic!("expected websocket mode, got {other:?}"),
    }

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_toml_file_loaded() {
    let dir = std::env::temp_dir().join(format!("acp-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"url = "http://from-toml:4000"
log_level = "warn"
metrics_port = 7777
otlp_endpoint = "http://collector:4318"
"#,
    )
    .unwrap();

    let args = Args::parse_from(["acp-bridge", "--config", path.to_str().unwrap(), "stdio"]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(cfg.url, "http://from-toml:4000");
    assert_eq!(cfg.log_level, "warn");
    assert_eq!(cfg.metrics_port, Some(7777));
    assert_eq!(cfg.otlp_endpoint.as_deref(), Some("http://collector:4318"));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_cli_overrides_toml() {
    let dir = std::env::temp_dir().join(format!("acp-test-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"url = "http://from-toml:4000"
log_level = "warn"
otlp_endpoint = "http://from-toml:4318"
"#,
    )
    .unwrap();

    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        path.to_str().unwrap(),
        "--url",
        "http://from-cli:5000",
        "--otlp-endpoint",
        "http://from-cli:4318",
        "stdio",
    ]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(cfg.url, "http://from-cli:5000");
    assert_eq!(cfg.log_level, "warn");
    assert_eq!(cfg.otlp_endpoint.as_deref(), Some("http://from-cli:4318"));

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_invalid_toml_errors_point_to_example() {
    let dir = std::env::temp_dir().join(format!("acp-test-bad-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, "this is not = valid = toml = [").unwrap();

    let args = Args::parse_from(["acp-bridge", "--config", path.to_str().unwrap(), "stdio"]);
    let result = Config::resolve(args);
    let err = result.expect_err("invalid TOML must error");
    assert!(
        err.to_string().contains("config.toml.example"),
        "error must point to the example file: {err}"
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_http_mode_requires_command() {
    let args = Args::parse_from(["acp-bridge", "--config", "/nonexistent/config.toml", "http"]);
    let err = Config::resolve(args).expect_err("missing agent command must error");
    assert!(
        matches!(err, Error::AgentCommandMissing),
        "unexpected error: {err}"
    );
    assert!(
        err.to_string().contains("config.toml.example"),
        "error must point to the example file: {err}"
    );
}

#[test]
fn test_http_mode_cli_options() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "http",
        "--listen",
        "0.0.0.0:9000",
        "--command",
        "my-acp-agent",
        "--arg",
        "--acp-stdio",
        "--arg",
        "--config=/etc/acp-agent.toml",
    ]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(
        cfg.mode,
        BridgeMode::Http(HttpConfig {
            listen: "0.0.0.0:9000".to_string(),
            command: "my-acp-agent".to_string(),
            args: vec![
                "--acp-stdio".to_string(),
                "--config=/etc/acp-agent.toml".to_string()
            ],
        })
    );
}

#[test]
fn test_http_mode_toml_section_and_cli_precedence() {
    let dir = std::env::temp_dir().join(format!("acp-test-http-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"[http]
listen = "127.0.0.1:7070"
command = "from-toml"
args = ["a", "b"]
"#,
    )
    .unwrap();

    // File fills everything in; default listen is overridden by the file.
    let args = Args::parse_from(["acp-bridge", "--config", path.to_str().unwrap(), "http"]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(
        cfg.mode,
        BridgeMode::Http(HttpConfig {
            listen: "127.0.0.1:7070".to_string(),
            command: "from-toml".to_string(),
            args: vec!["a".to_string(), "b".to_string()],
        })
    );

    // Explicit CLI command/args win over the file.
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        path.to_str().unwrap(),
        "http",
        "--command",
        "from-cli",
        "--arg",
        "c",
    ]);
    let cfg = Config::resolve(args).unwrap();
    match cfg.mode {
        BridgeMode::Http(http) => {
            assert_eq!(http.command, "from-cli");
            assert_eq!(http.args, vec!["c".to_string()]);
            assert_eq!(http.listen, "127.0.0.1:7070");
        }
        other => panic!("expected http mode, got {other:?}"),
    }

    std::fs::remove_dir_all(&dir).ok();
}
