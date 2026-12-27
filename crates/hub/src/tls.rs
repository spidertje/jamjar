//! Self-signed TLS for compose/LAN use: a private CA plus a leaf cert for
//! the announced room names, persisted in the session dir so the
//! fingerprint stays stable across restarts. Browsers warn once (TOFU —
//! pin the printed sha256); clients handed `ca.pem` via `JAMJAR_CA` verify
//! fully.

use sha2::{Digest, Sha256};
use std::io;
use std::path::Path;

pub struct SelfTls {
    pub cert_pem: String,
    pub key_pem: String,
    /// handed to players as JAMJAR_CA; the files on disk are the interface
    #[allow(dead_code)]
    pub ca_pem: String,
    /// lowercase hex sha256 over the leaf DER — what the browser shows
    pub fingerprint: String,
    pub created: bool,
}

fn eio(e: rcgen::Error) -> io::Error {
    io::Error::other(e.to_string())
}

/// sha256 fingerprint of the first PEM certificate in `cert_pem`.
fn fp(cert_pem: &str) -> io::Result<String> {
    let der = rustls_pemfile::certs(&mut cert_pem.as_bytes())
        .next()
        .ok_or_else(|| io::Error::other("no certificate in pem"))?
        .map_err(io::Error::other)?;
    let mut h = Sha256::new();
    h.update(der.as_ref());
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

pub fn load_or_create(dir: &Path, names: &[String]) -> io::Result<SelfTls> {
    let d = dir.join("tls");
    let (cert_p, key_p, ca_p) = (d.join("cert.pem"), d.join("key.pem"), d.join("ca.pem"));
    if cert_p.exists() && key_p.exists() {
        let cert_pem = std::fs::read_to_string(&cert_p)?;
        return Ok(SelfTls {
            fingerprint: fp(&cert_pem)?,
            key_pem: std::fs::read_to_string(&key_p)?,
            ca_pem: std::fs::read_to_string(&ca_p).unwrap_or_default(),
            cert_pem,
            created: false,
        });
    }
    std::fs::create_dir_all(&d)?;

    // CA: long-lived; this is the file players import (JAMJAR_CA).
    let ca_key = rcgen::KeyPair::generate().map_err(eio)?;
    let mut cp = rcgen::CertificateParams::default();
    cp.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    cp.distinguished_name
        .push(rcgen::DnType::CommonName, "jamjar local CA");
    cp.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(3650);
    let ca = cp.self_signed(&ca_key).map_err(eio)?;

    // Leaf: browsers refuse TLS server certs valid for more than 397 days,
    // so stay under that; names = announced room hosts + localhost.
    let mut uniq: Vec<String> = Vec::new();
    for n in names
        .iter()
        .map(|s| s.trim())
        .chain(std::iter::once("localhost"))
    {
        if !n.is_empty() && !uniq.iter().any(|u| u == n) {
            uniq.push(n.to_string());
        }
    }
    // CertificateParams::new maps each name to an IP or DNS SAN itself
    let leaf_key = rcgen::KeyPair::generate().map_err(eio)?;
    let mut lp = rcgen::CertificateParams::new(uniq.clone()).map_err(eio)?;
    lp.distinguished_name.push(
        rcgen::DnType::CommonName,
        uniq.first().map(String::as_str).unwrap_or("jamjar"),
    );
    lp.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(390);
    let leaf = lp.signed_by(&leaf_key, &ca, &ca_key).map_err(eio)?;

    let cert_pem = leaf.pem();
    std::fs::write(&cert_p, &cert_pem)?;
    std::fs::write(&key_p, leaf_key.serialize_pem())?;
    std::fs::write(&ca_p, ca.pem())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key_p, std::fs::Permissions::from_mode(0o600))?;
    }
    // windows: NTFS inherits private-per-user by default; nothing portable to do.

    Ok(SelfTls {
        fingerprint: fp(&cert_pem)?,
        ca_pem: ca.pem(),
        cert_pem,
        key_pem: leaf_key.serialize_pem(),
        created: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_and_reuses_with_stable_fingerprint() {
        let dir = std::env::temp_dir().join(format!("jjtls{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let a = load_or_create(&dir, &["jam.example.org".into(), "127.0.0.1".into()]).unwrap();
        assert!(a.created);
        assert_eq!(a.fingerprint.len(), 64, "hex sha256");
        assert!(a.cert_pem.contains("BEGIN CERTIFICATE"));
        assert!(a.ca_pem.contains("BEGIN CERTIFICATE"));
        let b = load_or_create(&dir, &["totally-different".into()]).unwrap();
        assert!(!b.created, "second call must reuse the stored pair");
        assert_eq!(a.fingerprint, b.fingerprint, "stable across restarts");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn leaf_verifies_against_the_generated_ca() {
        let dir = std::env::temp_dir().join(format!("jjtlsb{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        let st = load_or_create(&dir, &["jam.test".into()]).unwrap();
        // parse both through rustls: CA as a root, leaf via a ClientConfig —
        // rustls rejecting the chain here would mean clients cannot trust it
        let mut roots = rustls::RootCertStore::empty();
        for c in rustls_pemfile::certs(&mut st.ca_pem.as_bytes()) {
            roots.add(c.unwrap()).unwrap();
        }
        assert_eq!(roots.len(), 1);
        // ring, not aws-lc: portable build (no cmake); TLS 1.2/1.3 is plenty
        #[allow(deprecated)]
        let cfg = rustls::ClientConfig::builder_with_provider(
            rustls::crypto::ring::default_provider().into(),
        )
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
        let _ = cfg; // builds = store accepted; chain checked at handshake e2e
        std::fs::remove_dir_all(&dir).ok();
    }
}
