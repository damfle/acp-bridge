//! Tests for configuration resolution.

use super::*;
use clap::Parser;

fn args(argv: &[&str]) -> Args {
    Args::parse_from(argv)
}

/// Write a TOML config file in a throwaway directory; returns its path.
fn write_config(tag: &str, content: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("acp-config-test-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("config.toml");
    std::fs::write(&path, content).unwrap();
    path
}

#[test]
fn missing_url_is_an_error() {
    let a = args(&["acp-bridge", "--config", "/nonexistent/config.toml"]);
    assert!(matches!(Config::resolve(a), Err(Error::MissingUrl)));
}

#[test]
fn non_websocket_scheme_is_rejected() {
    for url in [
        "http://127.0.0.1:3000",
        "https://x/acp",
        "127.0.0.1:8080",
        "",
    ] {
        let a = args(&[
            "acp-bridge",
            "--config",
            "/nonexistent/config.toml",
            "--url",
            url,
        ]);
        assert!(
            matches!(Config::resolve(a), Err(Error::InvalidUrlScheme { .. })),
            "url {url:?} must be rejected"
        );
    }
}

#[test]
fn cli_url_wins_over_file() {
    let path = write_config(
        "precedence",
        "url = \"ws://file:1/acp\"\nlog_level = \"debug\"\n",
    );
    let a = args(&[
        "acp-bridge",
        "--config",
        path.to_str().unwrap(),
        "--url",
        "ws://cli:2/acp",
    ]);
    let cfg = Config::resolve(a).unwrap();
    assert_eq!(cfg.url, "ws://cli:2/acp");
    // Options not set on the CLI still come from the file.
    assert_eq!(cfg.log_level, "debug");
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn file_url_is_used_when_cli_unset() {
    let path = write_config("file-url", "url = \"wss://file:1/acp\"\n");
    let a = args(&["acp-bridge", "--config", path.to_str().unwrap()]);
    let cfg = Config::resolve(a).unwrap();
    assert_eq!(cfg.url, "wss://file:1/acp");
    assert!(cfg.uses_tls());
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn defaults_apply_when_unset() {
    let a = args(&[
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "--url",
        "ws://127.0.0.1:8080/acp",
    ]);
    let cfg = Config::resolve(a).unwrap();
    assert_eq!(cfg.log_level, "info");
    assert!(!cfg.log_file.is_empty());
    assert_eq!(cfg.otlp_endpoint, None);
    assert_eq!(cfg.tls, TlsConfig::default());
    assert!(!cfg.uses_tls());
}

#[test]
fn all_options_resolve_from_cli() {
    let a = args(&[
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "--url",
        "wss://agent:8443/acp",
        "--log-level",
        "trace",
        "--log-file",
        "stderr",
        "--otlp-endpoint",
        "http://collector:4318",
        "--tls-ca-cert",
        "/etc/pki/ca.pem",
    ]);
    let cfg = Config::resolve(a).unwrap();
    assert_eq!(cfg.url, "wss://agent:8443/acp");
    assert_eq!(cfg.log_level, "trace");
    assert_eq!(cfg.log_file, "stderr");
    assert_eq!(cfg.otlp_endpoint.as_deref(), Some("http://collector:4318"));
    assert_eq!(
        cfg.tls.ca_cert.as_deref(),
        Some(std::path::Path::new("/etc/pki/ca.pem"))
    );
    assert!(cfg.uses_tls());
    assert!(cfg.tls.is_enabled());
}

#[test]
fn unparseable_toml_is_an_error() {
    let path = write_config("bad-toml", "url = [not valid\n");
    let a = args(&["acp-bridge", "--config", path.to_str().unwrap()]);
    assert!(matches!(Config::resolve(a), Err(Error::ConfigParse { .. })));
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
}

#[test]
fn unknown_toml_keys_are_ignored() {
    // Forward compatibility: extra keys in the file must not break resolution.
    let path = write_config(
        "extra-keys",
        "url = \"ws://127.0.0.1:8080/acp\"\nunknown_option = 42\n",
    );
    let a = args(&["acp-bridge", "--config", path.to_str().unwrap()]);
    let cfg = Config::resolve(a).unwrap();
    assert_eq!(cfg.url, "ws://127.0.0.1:8080/acp");
    std::fs::remove_dir_all(path.parent().unwrap()).ok();
}
