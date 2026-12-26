//! Encrypted connections, with rustls. Its algorithms come from Graviola, which is written
//! in Rust and needs a processor with AVX2.

use std::{
    env, fs, io,
    net::TcpStream,
    sync::{Arc, Mutex},
};

use rustls::{
    ClientConfig, ClientConnection, DigitallySignedStruct, RootCertStore, SignatureScheme,
    StreamOwned,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
};

use super::Failure;

/// Where the certificates of the authorities are.
const AUTHORITIES: &str = "/etc/ssl/certs/ca-certificates.crt";

pub type Stream = StreamOwned<ClientConnection, TcpStream>;

#[derive(Default, Clone, PartialEq)]
pub struct Trust {
    pub accepts_all: bool,
    pub authorities: Option<String>,
    /// A certificate of our own and its key.
    pub certificate: Option<(String, String)>,
}

/// Accepts every certificate, for `-k`.
#[derive(Debug)]
struct Anybody(Arc<CryptoProvider>);

impl ServerCertVerifier for Anybody {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            certificate,
            signature,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Whether the processor has what the algorithms need.
pub fn is_supported() -> bool {
    #[cfg(target_arch = "x86_64")]
    return is_x86_feature_detected!("avx2")
        && is_x86_feature_detected!("aes")
        && is_x86_feature_detected!("pclmulqdq")
        && is_x86_feature_detected!("adx")
        && is_x86_feature_detected!("bmi1")
        && is_x86_feature_detected!("bmi2");
    #[cfg(not(target_arch = "x86_64"))]
    true
}

fn authorities(trust: &Trust) -> Result<RootCertStore, Failure> {
    let given = trust.authorities.clone();
    let given = given
        .or_else(|| env::var("CURL_CA_BUNDLE").ok())
        .or_else(|| env::var("SSL_CERT_FILE").ok());
    let file = given
        .filter(|file| !file.is_empty())
        .unwrap_or_else(|| AUTHORITIES.into());
    let fail = || {
        Failure::new(
            77,
            format!("error setting certificate verify locations:  CAfile: {file} CApath: none"),
        )
    };
    let text = fs::read(&file).map_err(|_| fail())?;
    let mut store = RootCertStore::empty();
    for certificate in CertificateDer::pem_slice_iter(&text) {
        // A few old ones can be in a form that is no longer allowed.
        let _ = store.add(certificate.map_err(|_| fail())?);
    }
    if store.is_empty() {
        Err(fail())
    } else {
        Ok(store)
    }
}

/// The settings for a trust, which are kept for the next connection. They also remember the keys
/// that were agreed on with servers, so that connecting again takes one round less.
fn settings(trust: &Trust) -> Result<Arc<ClientConfig>, Failure> {
    static LAST: Mutex<Option<(Trust, Arc<ClientConfig>)>> = Mutex::new(None);
    let mut last = LAST.lock().unwrap();
    if let Some((_, config)) = last.as_ref().filter(|(known, _)| known == trust) {
        return Ok(config.clone());
    }
    let config = Arc::new(make_settings(trust)?);
    *last = Some((trust.clone(), config.clone()));
    Ok(config)
}

fn make_settings(trust: &Trust) -> Result<ClientConfig, Failure> {
    let provider = Arc::new(rustls_graviola::default_provider());
    let config = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|err| wrong(&err))?;
    let config = match trust.accepts_all {
        true => config
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(Anybody(provider))),
        false => config.with_root_certificates(authorities(trust)?),
    };
    let mut config = match &trust.certificate {
        None => config.with_no_client_auth(),
        Some((certificate, key)) => {
            let fail = |file: &str| {
                Failure::new(
                    58,
                    format!("could not load PEM client certificate from {file}"),
                )
            };
            let certificates = CertificateDer::pem_file_iter(certificate)
                .and_then(Iterator::collect)
                .map_err(|_| fail(certificate))?;
            let key = PrivateKeyDer::from_pem_file(key).map_err(|_| fail(key))?;
            config
                .with_client_auth_cert(certificates, key)
                .map_err(|_| fail(certificate))?
        }
    };
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

fn wrong(message: &dyn std::fmt::Display) -> Failure {
    Failure::new(35, format!("TLS connect error: {message}"))
}

/// Agrees on keys with the server, and checks who it is.
pub fn connect(mut stream: TcpStream, host: &str, trust: &Trust) -> Result<Stream, Failure> {
    if !is_supported() {
        return Err(wrong(
            &"the processor is too old for encryption here; it has no AVX2",
        ));
    }
    let name = ServerName::try_from(host.to_owned()).map_err(|err| wrong(&err))?;
    let mut connection =
        ClientConnection::new(settings(trust)?, name).map_err(|err| wrong(&err))?;
    while connection.is_handshaking() {
        if let Err(err) = connection.complete_io(&mut stream) {
            return Err(explain(&err));
        }
    }
    Ok(StreamOwned::new(connection, stream))
}

fn explain(err: &io::Error) -> Failure {
    use rustls::CertificateError;
    if matches!(
        err.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    ) {
        return Failure::new(28, "SSL connection timeout");
    }
    let inner = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>());
    match inner {
        Some(rustls::Error::InvalidCertificate(problem)) => {
            let problem = match problem {
                CertificateError::UnknownIssuer => "unable to get local issuer certificate".into(),
                CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                    "certificate has expired".into()
                }
                CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                    "certificate is not yet valid".into()
                }
                CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. } => {
                    return Failure::new(
                        60,
                        format!(
                            "SSL: no alternative certificate subject name matches target host name: {problem}"
                        ),
                    );
                }
                other => other.to_string(),
            };
            Failure::new(60, format!("SSL certificate problem: {problem}"))
        }
        Some(rustls::Error::InvalidMessage(_)) => {
            Failure::new(35, "TLS connect error: the server does not speak TLS")
        }
        _ => Failure::new(35, format!("TLS connect error: {err}")),
    }
}
