use std::collections::{HashMap, VecDeque};
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::{fs::File, io::BufReader};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use rustls::{
    DigitallySignedStruct, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature},
    pki_types::{
        CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime, pem::PemObject,
    },
    server::danger::{ClientCertVerified, ClientCertVerifier},
};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Pem(#[from] rustls::pki_types::pem::Error),
    #[error(transparent)]
    Rcgen(#[from] rcgen::Error),
    #[error(transparent)]
    Rustls(#[from] rustls::Error),
}

/// An X.509 certificate chain and its private key, used to authenticate
/// TLS connections. Peers present self-signed certificates, so identity
/// is established by pinning the certificate fingerprint rather than by
/// chain validation.
#[derive(PartialEq, Debug)]
pub struct Certificate {
    /// DER-encoded certificates.
    pub certificate: Vec<CertificateDer<'static>>,
    /// DER-encoded PKCS#8 private key.
    pub private_key: PrivatePkcs8KeyDer<'static>,
}

impl Clone for Certificate {
    fn clone(&self) -> Self {
        Certificate {
            certificate: self.certificate.clone(),
            private_key: self.private_key.clone_key(),
        }
    }
}

impl Certificate {
    /// Parse a certificate chain and its private key from ASCII PEM
    /// data. The order of the PEM blocks does not matter; at least one
    /// certificate and one PKCS#8 private key (`PRIVATE KEY` block, the
    /// format we generate) are required.
    pub fn from_pem(pem: &str) -> Result<Self, Error> {
        let certificate =
            CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<Result<Vec<_>, _>>()?;
        if certificate.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "no certificate found in PEM data",
            )
            .into());
        }
        let private_key = PrivatePkcs8KeyDer::pem_slice_iter(pem.as_bytes())
            .next()
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "no private key found in PEM data",
                )
            })??;
        Ok(Certificate {
            certificate,
            private_key,
        })
    }
}

/// Error returned when a peer certificate fails client-side pinning.
#[derive(Debug, Error)]
pub enum ConnectRejected {
    #[error("peer certificate fingerprint `{0}` is not authorized")]
    Unauthorized(String),
}

/// Check a peer's DER-encoded certificate against the authorized
/// fingerprints. This is the client-side counterpart to the listener's
/// peer-certificate check: when we dial a peer, its certificate must be
/// one we have authorized.
pub fn verify_client_side(
    cert_der: &[u8],
    authorized: &HashMap<String, String>,
) -> Result<(), ConnectRejected> {
    let fingerprint = generate_fingerprint(cert_der);
    if authorized.contains_key(&fingerprint) {
        Ok(())
    } else {
        Err(ConnectRejected::Unauthorized(fingerprint))
    }
}

/// Shared registry of the authorized-fingerprints map.
///
/// The service installs the same map the listener uses to verify
/// incoming connections, so the dialer can pin outgoing peer
/// certificates to it as well (`client_config`).
static AUTHORIZED_KEYS: OnceLock<Arc<RwLock<HashMap<String, String>>>> = OnceLock::new();

/// Install the shared authorized-fingerprints map (no-op if a map is
/// already installed).
pub(crate) fn share_authorized_keys(keys: Arc<RwLock<HashMap<String, String>>>) {
    let _ = AUTHORIZED_KEYS.set(keys);
}

/// The installed authorized-fingerprints map, if any.
pub(crate) fn authorized_keys() -> Option<Arc<RwLock<HashMap<String, String>>>> {
    AUTHORIZED_KEYS.get().cloned()
}

/// Slot where the TLS verifier records the fingerprint of the last
/// rejected peer certificate, so the dialer can report a precise error.
pub(crate) type RejectedFingerprint = Arc<Mutex<Option<String>>>;

/// Build the TLS client configuration used to dial peers.
///
/// The peer certificate is verified by its SHA-256 fingerprint against
/// `authorized` (mutual pinning); our own certificate authenticates us
/// to the peer. Returns the configuration together with the slot the
/// verifier records rejected peer fingerprints in.
pub(crate) fn client_config(
    cert: &Certificate,
    authorized: Arc<RwLock<HashMap<String, String>>>,
) -> Result<(rustls::ClientConfig, RejectedFingerprint), Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let rejected: RejectedFingerprint = Arc::new(Mutex::new(None));
    let verifier: Arc<dyn ServerCertVerifier> = Arc::new(FingerprintVerifier {
        authorized,
        rejected: rejected.clone(),
        provider: provider.clone(),
    });
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(
            cert.certificate.clone(),
            PrivateKeyDer::Pkcs8(cert.private_key.clone_key()),
        )?;
    Ok((config, rejected))
}

/// Queue of fingerprints of client certificates that failed the
/// listener's pinning check. The server-side verifier enqueues; the
/// listener pops and surfaces a rejected-connection event for each, so
/// the UI can offer to authorize the peer.
pub(crate) type RejectedAttempts = Arc<Mutex<VecDeque<String>>>;

/// Build the TLS server configuration used to accept peers.
///
/// Incoming client certificates are verified by their SHA-256
/// fingerprint against `authorized` (mutual pinning); our own
/// certificate authenticates us to the peer. The fingerprint of every
/// rejected client certificate is pushed onto `rejected`, so the
/// listener can surface the connection attempt for UI approval.
pub(crate) fn server_config(
    cert: &Certificate,
    authorized: Arc<RwLock<HashMap<String, String>>>,
    rejected: RejectedAttempts,
) -> Result<rustls::ServerConfig, Error> {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier: Arc<dyn ClientCertVerifier> = Arc::new(ClientFingerprintVerifier {
        authorized,
        rejected,
        provider: provider.clone(),
    });
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(
            cert.certificate.clone(),
            PrivateKeyDer::Pkcs8(cert.private_key.clone_key()),
        )?;
    Ok(config)
}

/// Verifies the client certificate by its SHA-256 fingerprint against
/// the authorized-fingerprints map. Clients present self-signed
/// certificates, so standard X.509 chain validation is skipped
/// (TOFU/pinning); identity is pinned to the fingerprint the user
/// authorized.
#[derive(Debug)]
struct ClientFingerprintVerifier {
    authorized: Arc<RwLock<HashMap<String, String>>>,
    rejected: RejectedAttempts,
    provider: Arc<CryptoProvider>,
}

impl ClientCertVerifier for ClientFingerprintVerifier {
    fn root_hint_subjects(&self) -> &[rustls::DistinguishedName] {
        // no CA name hints: clients always present their single
        // self-signed certificate regardless
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        let authorized = match self.authorized.read() {
            Ok(authorized) => authorized,
            Err(_) => {
                log::error!("authorized fingerprints lock poisoned, rejecting client");
                return Err(rustls::Error::General(
                    "authorized fingerprints lock poisoned".to_owned(),
                ));
            }
        };
        match verify_client_side(end_entity.as_ref(), &authorized) {
            Ok(()) => Ok(ClientCertVerified::assertion()),
            Err(ConnectRejected::Unauthorized(fingerprint)) => {
                log::warn!("rejected client certificate: unauthorized fingerprint {fingerprint}");
                if let Ok(mut rejected) = self.rejected.lock() {
                    rejected.push_back(fingerprint);
                }
                Err(rustls::Error::General(
                    "client certificate is not authorized".to_owned(),
                ))
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Verifies the peer certificate by its SHA-256 fingerprint against the
/// authorized-fingerprints map. Peers present self-signed certificates,
/// so standard X.509 chain validation is skipped; identity is pinned to
/// the fingerprint the user authorized.
#[derive(Debug)]
struct FingerprintVerifier {
    authorized: Arc<RwLock<HashMap<String, String>>>,
    rejected: RejectedFingerprint,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for FingerprintVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let authorized = match self.authorized.read() {
            Ok(authorized) => authorized,
            Err(_) => {
                log::error!("authorized fingerprints lock poisoned, rejecting peer");
                return Err(rustls::Error::General(
                    "authorized fingerprints lock poisoned".to_owned(),
                ));
            }
        };
        match verify_client_side(end_entity.as_ref(), &authorized) {
            Ok(()) => Ok(ServerCertVerified::assertion()),
            Err(ConnectRejected::Unauthorized(fingerprint)) => {
                log::warn!(
                    "rejected connection attempt: unauthorized peer fingerprint {fingerprint}"
                );
                if let Ok(mut rejected) = self.rejected.lock() {
                    *rejected = Some(fingerprint);
                }
                Err(rustls::Error::General(
                    "peer certificate is not authorized".to_owned(),
                ))
            }
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

pub fn generate_fingerprint(cert: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(cert);
    let bytes = hash
        .finalize()
        .iter()
        .map(|x| format!("{x:02x}"))
        .collect::<Vec<_>>();
    bytes.join(":").to_lowercase()
}

pub fn certificate_fingerprint(cert: &Certificate) -> String {
    let certificate = cert.certificate.first().expect("certificate missing");
    generate_fingerprint(certificate)
}

/// load certificate from file
pub fn load_certificate(path: &Path) -> Result<Certificate, Error> {
    let f = File::open(path)?;

    let mut reader = BufReader::new(f);
    let mut pem = String::new();
    reader.read_to_string(&mut pem)?;
    Certificate::from_pem(pem.as_str())
}

pub(crate) fn load_or_generate_key_and_cert(path: &Path) -> Result<Certificate, Error> {
    if path.exists() && path.is_file() {
        Ok(load_certificate(path)?)
    } else {
        generate_key_and_cert(path)
    }
}

pub(crate) fn generate_key_and_cert(path: &Path) -> Result<Certificate, Error> {
    let rcgen::CertifiedKey { cert, key_pair } =
        rcgen::generate_simple_self_signed(vec!["ignored".to_owned()])?;
    // persist both PEM blocks (private key first, matching the on-disk
    // format written by earlier versions) so the certificate — and with
    // it the peer-visible fingerprint — survives restarts
    let serialized = format!("{}{}", key_pair.serialize_pem(), cert.pem());
    let parent = path.parent().expect("is a path");
    fs::create_dir_all(parent)?;
    let f = File::create(path)?;
    #[cfg(unix)]
    {
        let mut perm = f.metadata()?.permissions();
        perm.set_mode(0o400); /* r-- --- --- */
        f.set_permissions(perm)?;
    }
    /* FIXME windows permissions */
    let mut writer = BufWriter::new(f);
    writer.write_all(serialized.as_bytes())?;
    Certificate::from_pem(&serialized)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport;
    use std::time::Duration;
    use tokio::net::TcpStream;

    const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);

    fn self_signed_cert() -> Certificate {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["ignored".to_owned()]).unwrap();
        Certificate {
            certificate: vec![cert.der().to_owned()],
            private_key: PrivatePkcs8KeyDer::from(key_pair.serialize_der()),
        }
    }

    /// `from_pem` must accept the on-disk format written by
    /// `generate_key_and_cert`: private key PEM block first, then the
    /// certificate block.
    #[test]
    fn certificate_from_pem_accepts_key_first_order() {
        let rcgen::CertifiedKey { cert, key_pair } =
            rcgen::generate_simple_self_signed(vec!["ignored".to_owned()]).unwrap();
        let pem = format!("{}{}", key_pair.serialize_pem(), cert.pem());
        let parsed = Certificate::from_pem(&pem).unwrap();
        assert_eq!(parsed.certificate[0].as_ref(), cert.der().as_ref());
        assert_eq!(
            parsed.private_key.secret_pkcs8_der(),
            key_pair.serialize_der()
        );
    }

    fn cert_fingerprint(cert: &Certificate) -> String {
        generate_fingerprint(cert.certificate[0].as_ref())
    }

    fn authorized_map(fingerprints: &[String]) -> Arc<RwLock<HashMap<String, String>>> {
        Arc::new(RwLock::new(
            fingerprints
                .iter()
                .map(|fp| (fp.clone(), "test".to_owned()))
                .collect(),
        ))
    }

    /// A connected TCP pair over localhost.
    async fn loopback_pair() -> (TcpStream, TcpStream) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (client, server) = tokio::join!(TcpStream::connect(addr), listener.accept());
        (client.unwrap(), server.unwrap().0)
    }

    #[tokio::test]
    async fn server_config_accepts_authorized_client() {
        let server_cert = self_signed_cert();
        let client_cert = self_signed_cert();
        let rejected: RejectedAttempts = Default::default();
        let server_tls = server_config(
            &server_cert,
            authorized_map(&[cert_fingerprint(&client_cert)]),
            rejected.clone(),
        )
        .unwrap();
        let (client_tls, _) = client_config(
            &client_cert,
            authorized_map(&[cert_fingerprint(&server_cert)]),
        )
        .unwrap();

        let (client_stream, server_stream) = loopback_pair().await;
        let (client, server) = tokio::time::timeout(HANDSHAKE_DEADLINE, async {
            tokio::join!(
                transport::dial(client_stream, client_tls),
                transport::accept(server_stream, server_tls)
            )
        })
        .await
        .expect("handshake did not complete in time");

        assert!(
            client.is_ok(),
            "client handshake failed: {:?}",
            client.err()
        );
        assert!(
            server.is_ok(),
            "server handshake failed: {:?}",
            server.err()
        );
        assert!(rejected.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn server_config_rejects_unauthorized_client_and_queues_fingerprint() {
        let server_cert = self_signed_cert();
        let client_cert = self_signed_cert();
        let rejected: RejectedAttempts = Default::default();
        let server_tls =
            server_config(&server_cert, authorized_map(&[]), rejected.clone()).unwrap();
        let (client_tls, _) = client_config(
            &client_cert,
            authorized_map(&[cert_fingerprint(&server_cert)]),
        )
        .unwrap();

        let (client_stream, server_stream) = loopback_pair().await;
        // the client's handshake result is deliberately ignored (TLS 1.3
        // lets the client finish its flight before the server's rejection
        // alert arrives); the server side is the deterministic gate
        let (_client, server) = tokio::time::timeout(HANDSHAKE_DEADLINE, async {
            tokio::join!(
                transport::dial(client_stream, client_tls),
                transport::accept(server_stream, server_tls)
            )
        })
        .await
        .expect("handshake did not complete in time");

        // the handshake must fail on the server side; the client may
        // complete its own flight before the server's rejection alert
        // arrives, so only the server side is deterministic here
        assert!(server.is_err(), "server handshake unexpectedly succeeded");

        // the server queued the client's fingerprint for UI surfacing
        let rejected = rejected.lock().unwrap();
        assert_eq!(rejected.len(), 1);
        assert_eq!(*rejected.front().unwrap(), cert_fingerprint(&client_cert));
    }
}
