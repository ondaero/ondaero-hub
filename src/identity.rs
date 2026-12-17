// SPDX-License-Identifier: GPL-3.0-or-later
//! The hub's own TLS certificate: made once and kept beside the data (`<data>/tls/cert.pem`, `key.pem`).
//!
//! No certificate authority or domain is needed: devices pin the certificate's fingerprint. They learn it from the
//! QR code (or from the hub's answer on the local network), and joining proves both sides saw the same one
//! (`joining::proof`). A certificate the Python hub made is used as it is, so pins stay valid.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Arc;

use ring::digest::{SHA256, digest};
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

pub struct Identity {
    pub cert: CertificateDer<'static>,
    pub key: PrivateKeyDer<'static>,
    /// SHA-256 of the DER certificate, lowercase hex: what devices pin.
    pub fingerprint: String,
}

impl Identity {
    pub fn server_config(&self) -> io::Result<Arc<rustls::ServerConfig>> {
        // ring, not aws-lc-rs: it builds for the Raspberry Pi from any computer without cmake. Post-quantum key
        // exchange is not needed for what the devices pin (an ECDSA P-256 certificate).
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let config = rustls::ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_no_client_auth()
            .with_single_cert(vec![self.cert.clone()], self.key.clone_key())
            .map_err(io::Error::other)?;
        Ok(Arc::new(config))
    }
}

pub fn fingerprint_of(der: &[u8]) -> String {
    hex::encode(digest(&SHA256, der))
}

/// The certificate in `folder`, made there the first time.
pub fn identity(folder: &Path) -> io::Result<Identity> {
    make_folder(folder)?;
    let cert_path = folder.join("cert.pem");
    let key_path = folder.join("key.pem");
    if !(cert_path.is_file() && key_path.is_file()) {
        let (cert, key) = make()?;
        write_private(&key_path, key.as_bytes())?;
        fs::write(&cert_path, cert)?;
    }
    let cert = CertificateDer::from_pem_file(&cert_path).map_err(io::Error::other)?;
    let key = PrivateKeyDer::from_pem_file(&key_path).map_err(io::Error::other)?;
    let fingerprint = fingerprint_of(&cert);
    Ok(Identity { cert, key, fingerprint })
}

/// A new ECDSA P-256 certificate for "Ondaero Hub", good for a hundred years: (certificate, key) as PEM.
fn make() -> io::Result<(String, String)> {
    use rcgen::{CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, PKCS_ECDSA_P256_SHA256, SerialNumber};
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(io::Error::other)?;
    let mut params = CertificateParams::default();
    let mut name = DistinguishedName::new();
    name.push(DnType::CommonName, "Ondaero Hub");
    params.distinguished_name = name;
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(36500);
    params.is_ca = IsCa::ExplicitNoCa;
    let mut serial = crate::random::bytes(16);
    serial[0] &= 0x7f;
    params.serial_number = Some(SerialNumber::from_slice(&serial));
    let cert = params.self_signed(&key).map_err(io::Error::other)?;
    Ok((cert.pem(), key.serialize_pem()))
}

/// `folder`, made (mode 0700) if it is not there yet.
pub fn make_folder(folder: &Path) -> io::Result<()> {
    if folder.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(folder)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(folder, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// A file only its owner reads (mode 0600).
pub fn write_private(path: &Path, data: &[u8]) -> io::Result<()> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)
}
