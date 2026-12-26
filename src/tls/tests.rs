//! Unit tests for the TLS module.

use super::*;
use crate::config::{Args, Config};
use clap::Parser;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("acp-tls-{tag}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Generate a throwaway PKI (CA + client cert) and write the PEM files
fn write_pki(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::from_params(&ca_params, &ca_key);

    let mut client_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    client_params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ClientAuth];
    let client_key = rcgen::KeyPair::generate().unwrap();
    let client_cert = client_params.signed_by(&client_key, &issuer).unwrap();

    let ca_path = dir.join("ca.pem");
    let cert_path = dir.join("client.pem");
    let key_path = dir.join("client-key.pem");
    std::fs::write(&ca_path, ca_cert.pem()).unwrap();
    std::fs::write(&cert_path, client_cert.pem()).unwrap();
    std::fs::write(&key_path, client_key.serialize_pem()).unwrap();
    (ca_path, cert_path, key_path)
}

#[test]
fn test_validate_pairs() {
    assert!(TlsConfig::default().validate().is_ok());
    let both = TlsConfig {
        client_cert: Some(PathBuf::from("c.pem")),
        client_key: Some(PathBuf::from("k.pem")),
        ..TlsConfig::default()
    };
    assert!(both.validate().is_ok());
    let cert_only = TlsConfig {
        client_cert: Some(PathBuf::from("c.pem")),
        ..TlsConfig::default()
    };
    assert!(matches!(
        cert_only.validate(),
        Err(Error::TlsIdentityIncomplete { .. })
    ));
    let key_only = TlsConfig {
        client_key: Some(PathBuf::from("k.pem")),
        ..TlsConfig::default()
    };
    assert!(matches!(
        key_only.validate(),
        Err(Error::TlsIdentityIncomplete { .. })
    ));
}

#[test]
fn test_apply_with_generated_pki_builds_client() {
    let dir = temp_dir("apply-ok");
    let (ca_path, cert_path, key_path) = write_pki(&dir);
    let tls = TlsConfig {
        ca_cert: Some(ca_path),
        client_cert: Some(cert_path),
        client_key: Some(key_path),
    };
    assert!(tls.is_enabled());
    assert!(tls.uses_mtls());
    let client = tls
        .apply(reqwest::Client::builder())
        .unwrap()
        .build()
        .unwrap();
    drop(client);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_apply_missing_file_is_tls_file_read() {
    let tls = TlsConfig {
        ca_cert: Some(PathBuf::from("/nonexistent/ca.pem")),
        ..TlsConfig::default()
    };
    let err = tls.apply(reqwest::Client::builder()).unwrap_err();
    assert!(matches!(err, Error::TlsFileRead { .. }), "got: {err}");
}

#[test]
fn test_apply_invalid_ca_pem() {
    let dir = temp_dir("bad-ca");
    let ca_path = dir.join("ca.pem");
    std::fs::write(&ca_path, b"not a pem").unwrap();
    let tls = TlsConfig {
        ca_cert: Some(ca_path),
        ..TlsConfig::default()
    };
    let err = tls.apply(reqwest::Client::builder()).unwrap_err();
    assert!(matches!(err, Error::TlsCaCertInvalid { .. }), "got: {err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_apply_invalid_identity_pem() {
    let dir = temp_dir("bad-id");
    let cert_path = dir.join("client.pem");
    let key_path = dir.join("client-key.pem");
    std::fs::write(&cert_path, b"not a cert").unwrap();
    std::fs::write(&key_path, b"not a key").unwrap();
    let tls = TlsConfig {
        client_cert: Some(cert_path),
        client_key: Some(key_path),
        ..TlsConfig::default()
    };
    let err = tls.apply(reqwest::Client::builder()).unwrap_err();
    assert!(
        matches!(err, Error::TlsIdentityInvalid { .. }),
        "got: {err}"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_apply_rejects_unpaired_identity() {
    let tls = TlsConfig {
        client_cert: Some(PathBuf::from("c.pem")),
        ..TlsConfig::default()
    };
    let err = tls.apply(reqwest::Client::builder()).unwrap_err();
    assert!(
        matches!(err, Error::TlsIdentityIncomplete { .. }),
        "got: {err}"
    );
}

#[test]
fn test_config_resolves_tls_from_cli() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "--tls-ca-cert",
        "/pki/ca.pem",
        "--tls-client-cert",
        "/pki/c.pem",
        "--tls-client-key",
        "/pki/k.pem",
        "stdio",
    ]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(cfg.tls.ca_cert.as_deref(), Some(Path::new("/pki/ca.pem")));
    assert_eq!(
        cfg.tls.client_cert.as_deref(),
        Some(Path::new("/pki/c.pem"))
    );
    assert_eq!(cfg.tls.client_key.as_deref(), Some(Path::new("/pki/k.pem")));
    assert!(cfg.tls.uses_mtls());
}

#[test]
fn test_config_resolves_tls_from_toml_and_cli_wins() {
    let dir = temp_dir("toml");
    let path = dir.join("config.toml");
    std::fs::write(
        &path,
        r#"tls_ca_cert = "/from-toml/ca.pem"
tls_client_cert = "/from-toml/c.pem"
tls_client_key = "/from-toml/k.pem"
"#,
    )
    .unwrap();

    let args = Args::parse_from(["acp-bridge", "--config", path.to_str().unwrap(), "stdio"]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(
        cfg.tls.ca_cert.as_deref(),
        Some(Path::new("/from-toml/ca.pem"))
    );
    assert_eq!(
        cfg.tls.client_key.as_deref(),
        Some(Path::new("/from-toml/k.pem"))
    );

    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        path.to_str().unwrap(),
        "--tls-ca-cert",
        "/from-cli/ca.pem",
        "stdio",
    ]);
    let cfg = Config::resolve(args).unwrap();
    assert_eq!(
        cfg.tls.ca_cert.as_deref(),
        Some(Path::new("/from-cli/ca.pem"))
    );
    // untouched keys fall through to the file
    assert_eq!(
        cfg.tls.client_cert.as_deref(),
        Some(Path::new("/from-toml/c.pem"))
    );

    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_config_rejects_unpaired_identity() {
    let args = Args::parse_from([
        "acp-bridge",
        "--config",
        "/nonexistent/config.toml",
        "--tls-client-cert",
        "/pki/c.pem",
        "stdio",
    ]);
    let err = Config::resolve(args).unwrap_err();
    assert!(
        matches!(err, Error::TlsIdentityIncomplete { .. }),
        "got: {err}"
    );
}

// --- WebSocket server TLS (wss://) ---

/// Write a self-signed server certificate (IP SAN 127.0.0.1) and PKCS#8 key
fn write_server_pki(dir: &Path) -> (PathBuf, PathBuf) {
    let mut params = rcgen::CertificateParams::new(vec!["127.0.0.1".to_string()]).unwrap();
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = params.self_signed(&key).unwrap();

    let cert_path = dir.join("server.pem");
    let key_path = dir.join("server-key.pem");
    std::fs::write(&cert_path, cert.pem()).unwrap();
    std::fs::write(&key_path, key.serialize_pem()).unwrap();
    (cert_path, key_path)
}

#[test]
fn test_ws_tls_load_valid_server_identity() {
    let dir = temp_dir("ws-load");
    let (cert, key) = write_server_pki(&dir);
    // Loading a valid chain + key must produce a usable server config; any
    // PEM or pairing problem is exercised by the error-case tests below.
    let _config = WsTlsConfig { cert, key }.load().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_ws_tls_load_missing_file() {
    let tls = WsTlsConfig {
        cert: PathBuf::from("/nonexistent/server.pem"),
        key: PathBuf::from("/nonexistent/server-key.pem"),
    };
    let err = tls.load().unwrap_err();
    assert!(matches!(err, Error::TlsFileRead { .. }), "got: {err}");
}

#[test]
fn test_ws_tls_load_invalid_cert_pem() {
    let dir = temp_dir("ws-badcert");
    let cert_path = dir.join("server.pem");
    let key_path = dir.join("server-key.pem");
    std::fs::write(&cert_path, b"not a cert").unwrap();
    std::fs::write(&key_path, b"whatever").unwrap();
    let err = WsTlsConfig {
        cert: cert_path,
        key: key_path,
    }
    .load()
    .unwrap_err();
    assert!(matches!(err, Error::WsTlsCertInvalid { .. }), "got: {err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_ws_tls_load_empty_key_file() {
    let dir = temp_dir("ws-nokey");
    let (cert_path, _) = write_server_pki(&dir);
    let key_path = dir.join("empty-key.pem");
    std::fs::write(&key_path, b"").unwrap();
    let err = WsTlsConfig {
        cert: cert_path,
        key: key_path,
    }
    .load()
    .unwrap_err();
    assert!(matches!(err, Error::WsTlsKeyInvalid { .. }), "got: {err}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn test_ws_tls_load_mismatched_cert_and_key() {
    let dir = temp_dir("ws-mismatch");
    let (cert_path, _) = write_server_pki(&dir);
    let other = temp_dir("ws-mismatch-b");
    let (_, key_path) = write_server_pki(&other);
    let err = WsTlsConfig {
        cert: cert_path,
        key: key_path,
    }
    .load()
    .unwrap_err();
    assert!(
        matches!(err, Error::WsTlsServerConfigInvalid { .. }),
        "got: {err}"
    );
    std::fs::remove_dir_all(&dir).ok();
    std::fs::remove_dir_all(&other).ok();
}
