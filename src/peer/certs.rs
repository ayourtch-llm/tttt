//! Certificate/key provisioning, X.509 chain verification, and transcript signing
//! for mutual certificate authentication over iroh QUIC channels.

use ring::rand::SystemRandom;
use ring::signature::{
    EcdsaKeyPair, Ed25519KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING, ECDSA_P384_SHA384_ASN1_SIGNING,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use std::path::Path;

pub const DEFAULT_CA_CN: &str = "tttt peer CA";
pub const DEFAULT_CA_ORG: &str = "tttt";

pub const ALG_ECDSA_P256_SHA256: &str = "ecdsa-p256-sha256";
pub const ALG_ECDSA_P384_SHA384: &str = "ecdsa-p384-sha384";
pub const ALG_ED25519: &str = "ed25519";

/// Write a secret file (private key, iroh secret key, or PSK) with mode `0600` on Unix.
pub fn write_secret_file(path: &Path, content: &str) -> Result<(), Box<dyn std::error::Error>> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(content.as_bytes())?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, content)?;
    }
    Ok(())
}

fn ca_params(cn: &str, org: &str) -> rcgen::CertificateParams {
    let mut params = rcgen::CertificateParams::default();
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, cn);
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, org);
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    params.key_usages = vec![
        rcgen::KeyUsagePurpose::KeyCertSign,
        rcgen::KeyUsagePurpose::CrlSign,
        rcgen::KeyUsagePurpose::DigitalSignature,
    ];
    params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    params.not_after = rcgen::date_time_ymd(2040, 1, 1);
    params
}

/// Generate a self-signed root CA (`ca.pem` + `ca.key.pem`) in `out_dir`.
pub fn init_ca(
    out_dir: &Path,
    cn: &str,
    org: &str,
    force: bool,
) -> Result<(std::path::PathBuf, std::path::PathBuf), Box<dyn std::error::Error>> {
    std::fs::create_dir_all(out_dir)?;
    let cert_path = out_dir.join("ca.pem");
    let key_path = out_dir.join("ca.key.pem");

    if !force && (cert_path.exists() || key_path.exists()) {
        return Err(format!(
            "CA files already exist in {} (pass --force to overwrite)",
            out_dir.display()
        )
        .into());
    }

    let key_pair = rcgen::KeyPair::generate()?;
    let params = ca_params(cn, org);
    let cert = params.self_signed(&key_pair)?;

    std::fs::write(&cert_path, cert.pem())?;
    write_secret_file(&key_path, &key_pair.serialize_pem())?;
    Ok((cert_path, key_path))
}

/// Generate a leaf certificate + private key (`<name>.pem` + `<name>.key.pem`)
/// signed by the given CA, usable for both mTLS server and client auth.
pub fn gen_cert(
    name: &str,
    ca_cert_path: &Path,
    ca_key_path: &Path,
    out_dir: &Path,
    extra_sans: &[String],
    ca_cn: &str,
    ca_org: &str,
    force: bool,
) -> Result<(std::path::PathBuf, std::path::PathBuf), Box<dyn std::error::Error>> {
    if name.trim().is_empty() || name.contains('/') || name.contains('\\') || name.contains("..") {
        return Err(format!("invalid certificate name: {name:?}").into());
    }
    if !ca_cert_path.exists() {
        return Err(format!("CA certificate not found: {}", ca_cert_path.display()).into());
    }
    std::fs::create_dir_all(out_dir)?;
    let cert_path = out_dir.join(format!("{name}.pem"));
    let key_path = out_dir.join(format!("{name}.key.pem"));

    if !force && (cert_path.exists() || key_path.exists()) {
        return Err(format!(
            "certificate files for '{}' already exist in {} (pass --force to overwrite)",
            name,
            out_dir.display()
        )
        .into());
    }

    let ca_key_pem = std::fs::read_to_string(ca_key_path)?;
    let ca_key = rcgen::KeyPair::from_pem(&ca_key_pem)?;
    let ca_cert = ca_params(ca_cn, ca_org).self_signed(&ca_key)?;

    let mut sans: Vec<String> = vec![
        name.to_string(),
        "localhost".to_string(),
        "127.0.0.1".to_string(),
        "::1".to_string(),
    ];
    for s in extra_sans {
        let trimmed = s.trim();
        if !trimmed.is_empty() && !sans.iter().any(|existing| existing == trimmed) {
            sans.push(trimmed.to_string());
        }
    }

    let mut leaf_params = rcgen::CertificateParams::new(sans)?;
    leaf_params
        .distinguished_name
        .push(rcgen::DnType::CommonName, name);
    leaf_params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, ca_org);
    leaf_params.is_ca = rcgen::IsCa::NoCa;
    leaf_params.key_usages = vec![
        rcgen::KeyUsagePurpose::DigitalSignature,
        rcgen::KeyUsagePurpose::KeyEncipherment,
    ];
    leaf_params.extended_key_usages = vec![
        rcgen::ExtendedKeyUsagePurpose::ServerAuth,
        rcgen::ExtendedKeyUsagePurpose::ClientAuth,
    ];
    leaf_params.not_before = rcgen::date_time_ymd(2020, 1, 1);
    leaf_params.not_after = rcgen::date_time_ymd(2040, 1, 1);

    let leaf_key = rcgen::KeyPair::generate()?;
    let leaf_cert = leaf_params.signed_by(&leaf_key, &ca_cert, &ca_key)?;

    // Sanity check that the generated leaf cert validates against the on-disk CA cert.
    let ca_ders = load_certs_pem(ca_cert_path)?;
    let leaf_der = CertificateDer::from(leaf_cert.der().to_vec());
    verify_cert_chain(&[leaf_der], &ca_ders, webpki::KeyUsage::server_auth(), Some(name))
        .map_err(|e| {
            format!(
                "generated cert did not verify against {} (check --ca-cn / --ca-org or CA key match): {e}",
                ca_cert_path.display()
            )
        })?;

    std::fs::write(&cert_path, leaf_cert.pem())?;
    write_secret_file(&key_path, &leaf_key.serialize_pem())?;
    Ok((cert_path, key_path))
}

/// Generate a cryptographically random 256-bit pre-shared key (URL-safe base64).
pub fn generate_psk() -> String {
    use base64::Engine;
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn load_certs_pem(path: &Path) -> Result<Vec<CertificateDer<'static>>, String> {
    let pem = std::fs::read(path)
        .map_err(|e| format!("failed to read cert {}: {e}", path.display()))?;
    let certs: Vec<_> = rustls_pemfile::certs(&mut &*pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("failed to parse PEM certs in {}: {e}", path.display()))?;
    if certs.is_empty() {
        return Err(format!("no certificates found in {}", path.display()));
    }
    Ok(certs)
}

pub fn load_private_key_pem(path: &Path) -> Result<PrivateKeyDer<'static>, String> {
    let pem = std::fs::read(path)
        .map_err(|e| format!("failed to read private key {}: {e}", path.display()))?;
    let key = rustls_pemfile::private_key(&mut &*pem)
        .map_err(|e| format!("failed to parse private key in {}: {e}", path.display()))?
        .ok_or_else(|| format!("no private key found in {}", path.display()))?;
    Ok(key)
}

/// Sign `transcript` with a PKCS#8 private key (ECDSA P-256, ECDSA P-384, or Ed25519).
/// Returns `(alg_name, signature_bytes)`.
pub fn sign_transcript(
    key: &PrivateKeyDer<'_>,
    transcript: &[u8],
) -> Result<(&'static str, Vec<u8>), String> {
    let pkcs8_der = match key {
        PrivateKeyDer::Pkcs8(k) => k.secret_pkcs8_der(),
        _ => {
            return Err(
                "private key must be PKCS#8 PEM (ECDSA P-256, ECDSA P-384, or Ed25519)".into(),
            );
        }
    };
    let rng = SystemRandom::new();
    if let Ok(kp) = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8_der, &rng) {
        let sig = kp
            .sign(&rng, transcript)
            .map_err(|_| "ECDSA P-256 signing failed".to_string())?;
        return Ok((ALG_ECDSA_P256_SHA256, sig.as_ref().to_vec()));
    }
    if let Ok(kp) = EcdsaKeyPair::from_pkcs8(&ECDSA_P384_SHA384_ASN1_SIGNING, pkcs8_der, &rng) {
        let sig = kp
            .sign(&rng, transcript)
            .map_err(|_| "ECDSA P-384 signing failed".to_string())?;
        return Ok((ALG_ECDSA_P384_SHA384, sig.as_ref().to_vec()));
    }
    if let Ok(kp) = Ed25519KeyPair::from_pkcs8_maybe_unchecked(pkcs8_der) {
        let sig = kp.sign(transcript);
        return Ok((ALG_ED25519, sig.as_ref().to_vec()));
    }
    Err("unsupported private key algorithm (expected ECDSA P-256, ECDSA P-384, or Ed25519 PKCS#8)".into())
}

/// Verify a peer X.509 certificate chain against `ca_certs` for the requested
/// Extended Key Usage (and optional expected subject/SAN DNS/IP name).
pub fn verify_cert_chain(
    peer_chain: &[CertificateDer<'_>],
    ca_certs: &[CertificateDer<'_>],
    usage: webpki::KeyUsage,
    expected_subject: Option<&str>,
) -> Result<(), String> {
    let (leaf_der, intermediates) = peer_chain
        .split_first()
        .ok_or_else(|| "empty peer certificate chain".to_string())?;
    let ee = webpki::EndEntityCert::try_from(leaf_der)
        .map_err(|e| format!("invalid peer leaf certificate: {e}"))?;
    let anchors: Vec<_> = ca_certs
        .iter()
        .map(webpki::anchor_from_trusted_cert)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("invalid CA certificate: {e}"))?;
    if anchors.is_empty() {
        return Err("no CA trust anchors loaded".into());
    }
    ee.verify_for_usage(
        webpki::ALL_VERIFICATION_ALGS,
        &anchors,
        intermediates,
        UnixTime::now(),
        usage,
        None,
        None,
    )
    .map_err(|e| format!("certificate chain verification failed: {e}"))?;

    if let Some(name) = expected_subject {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            let server_name = if let Ok(ip) = trimmed.parse::<std::net::IpAddr>() {
                ServerName::from(ip)
            } else {
                ServerName::try_from(trimmed.to_string())
                    .map_err(|_| format!("invalid expected subject name: {trimmed:?}"))?
            };
            ee.verify_is_valid_for_subject_name(&server_name)
                .map_err(|e| format!("certificate subject/SAN mismatch for '{trimmed}': {e}"))?;
        }
    }
    Ok(())
}

/// Verify both the peer's X.509 certificate chain AND its signature over `transcript`.
pub fn verify_peer_cert_and_signature(
    peer_chain: &[CertificateDer<'_>],
    ca_certs: &[CertificateDer<'_>],
    usage: webpki::KeyUsage,
    expected_subject: Option<&str>,
    alg: &str,
    transcript: &[u8],
    signature: &[u8],
) -> Result<(), String> {
    verify_cert_chain(peer_chain, ca_certs, usage, expected_subject)?;
    let leaf_der = &peer_chain[0];
    let ee = webpki::EndEntityCert::try_from(leaf_der)
        .map_err(|e| format!("invalid peer leaf certificate: {e}"))?;
    let sig_alg: &dyn rustls::pki_types::SignatureVerificationAlgorithm = match alg {
        ALG_ECDSA_P256_SHA256 => webpki::ring::ECDSA_P256_SHA256,
        ALG_ECDSA_P384_SHA384 => webpki::ring::ECDSA_P384_SHA384,
        ALG_ED25519 => webpki::ring::ED25519,
        other => return Err(format!("unsupported certificate signature algorithm: {other:?}")),
    };
    ee.verify_signature(sig_alg, transcript, signature)
        .map_err(|e| format!("peer certificate signature verification failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn init_ca_and_gen_cert_sign_and_verify_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let (ca_cert, ca_key) =
            init_ca(dir.path(), DEFAULT_CA_CN, DEFAULT_CA_ORG, false).unwrap();
        assert!(ca_cert.exists());
        assert!(ca_key.exists());

        // Refuses overwrite without --force.
        assert!(init_ca(dir.path(), DEFAULT_CA_CN, DEFAULT_CA_ORG, false).is_err());

        let (a_cert, a_key) = gen_cert(
            "node-a",
            &ca_cert,
            &ca_key,
            dir.path(),
            &["10.0.0.1".into(), "node-a.local".into()],
            DEFAULT_CA_CN,
            DEFAULT_CA_ORG,
            false,
        )
        .unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&a_key).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "private key must be 0600");
        }

        let ca_ders = load_certs_pem(&ca_cert).unwrap();
        let a_ders = load_certs_pem(&a_cert).unwrap();
        let a_priv = load_private_key_pem(&a_key).unwrap();

        let (alg, sig) = sign_transcript(&a_priv, b"channel-bound-transcript").unwrap();
        verify_peer_cert_and_signature(
            &a_ders,
            &ca_ders,
            webpki::KeyUsage::client_auth(),
            Some("node-a"),
            alg,
            b"channel-bound-transcript",
            &sig,
        )
        .unwrap();

        // Tampered transcript fails verification.
        assert!(verify_peer_cert_and_signature(
            &a_ders,
            &ca_ders,
            webpki::KeyUsage::client_auth(),
            Some("node-a"),
            alg,
            b"tampered-transcript",
            &sig,
        )
        .is_err());

        // Wrong expected subject fails verification.
        assert!(verify_peer_cert_and_signature(
            &a_ders,
            &ca_ders,
            webpki::KeyUsage::client_auth(),
            Some("wrong-node"),
            alg,
            b"channel-bound-transcript",
            &sig,
        )
        .is_err());
    }

    #[test]
    fn generate_psk_is_random_and_nonempty() {
        let a = generate_psk();
        let b = generate_psk();
        assert!(a.len() >= 40);
        assert_ne!(a, b);
    }
}
