//! TLS certificate handling for the gateway's external port.

use std::fs;
use std::io::{self, BufReader};
use std::path::Path;
use std::sync::{Arc, RwLock};
use std::time::SystemTime;

use rustls::ServerConfig;
use rustls::crypto::ring::sign::any_supported_type;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

/// The certificate chain and private key paths.
///
/// The file names match the Let's Encrypt layout used in the container, so a
/// certificate obtained elsewhere can be dropped in place.
pub fn certificate_paths(cert_dir: &str) -> (String, String) {
    (
        format!("{cert_dir}/fullchain.pem"),
        format!("{cert_dir}/privkey.pem"),
    )
}

/// Create a self signed certificate if none exists. Returns true if created.
pub fn ensure_certificate(cert_dir: &str) -> anyhow::Result<bool> {
    let (cert_path, key_path) = certificate_paths(cert_dir);

    if Path::new(&cert_path).is_file() && Path::new(&key_path).is_file() {
        return Ok(false);
    }

    fs::create_dir_all(cert_dir)?;
    // the subject and lifetime of the openssl command used in the container
    let mut params = rcgen::CertificateParams::new(vec!["*".to_string()])?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params
        .distinguished_name
        .push(rcgen::DnType::OrganizationName, "MYNVR DEFAULT CERT");
    params
        .distinguished_name
        .push(rcgen::DnType::CommonName, "*");
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let now = SystemTime::now();
    params.not_before = now.into();
    params.not_after = (now + std::time::Duration::from_secs(365 * 86400)).into();
    let key = rcgen::KeyPair::generate()?;
    let cert = params.self_signed(&key)?;
    fs::write(&key_path, key.serialize_pem())?;
    fs::write(&cert_path, cert.pem())?;
    Ok(true)
}

fn load_certified_key(cert_dir: &str) -> anyhow::Result<CertifiedKey> {
    let (cert_path, key_path) = certificate_paths(cert_dir);
    let certs = rustls_pemfile::certs(&mut BufReader::new(fs::File::open(&cert_path)?))
        .collect::<Result<Vec<_>, _>>()?;
    let key = rustls_pemfile::private_key(&mut BufReader::new(fs::File::open(&key_path)?))?
        .ok_or_else(|| io::Error::other(format!("no private key in {key_path}")))?;

    if certs.is_empty() {
        anyhow::bail!("no certificate in {cert_path}");
    }

    Ok(CertifiedKey::new(certs, any_supported_type(&key)?))
}

/// The certificate of the external port, which can be replaced while the
/// gateway runs, like the certsync service of the container does.
#[derive(Debug)]
pub struct CertResolver {
    key: RwLock<Arc<CertifiedKey>>,
}

impl ResolvesServerCert for CertResolver {
    fn resolve(&self, _: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        self.key.read().ok().map(|k| k.clone())
    }
}

impl CertResolver {
    pub fn load(cert_dir: &str) -> anyhow::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            key: RwLock::new(Arc::new(load_certified_key(cert_dir)?)),
        }))
    }

    pub fn reload(&self, cert_dir: &str) -> anyhow::Result<()> {
        let key = load_certified_key(cert_dir)?;
        *self
            .key
            .write()
            .expect("the certificate lock is never poisoned") = Arc::new(key);
        Ok(())
    }
}

/// The server config: TLS 1.3 only, like the Mozilla modern profile nginx
/// uses, without session tickets, and HTTP/1.1.
#[allow(deprecated)]
pub fn server_config(resolver: Arc<CertResolver>) -> anyhow::Result<ServerConfig> {
    let mut config = ServerConfig::builder_with_protocol_versions(&[&rustls::version::TLS13])
        .with_no_client_auth()
        .with_cert_resolver(resolver);
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config.send_tls13_tickets = 0;
    Ok(config)
}

/// The newest modification time of the certificate files.
pub fn certificate_mtime(cert_dir: &str) -> Option<SystemTime> {
    let (cert, key) = certificate_paths(cert_dir);
    [cert, key]
        .iter()
        .filter_map(|p| fs::metadata(p).and_then(|m| m.modified()).ok())
        .max()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[allow(deprecated)]
    fn creates_and_loads_a_certificate() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let dir = std::env::temp_dir().join(format!("mynvr-tls-{}", std::process::id()));
        let dir = dir.to_string_lossy().replace('\\', "/");
        assert!(ensure_certificate(&dir).unwrap());
        assert!(!ensure_certificate(&dir).unwrap());
        let resolver = CertResolver::load(&dir).unwrap();
        server_config(resolver.clone()).unwrap();
        resolver.reload(&dir).unwrap();
        assert!(certificate_mtime(&dir).is_some());
        let _ = fs::remove_dir_all(dir);
    }
}
