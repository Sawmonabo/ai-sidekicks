//! Platform authentication is authoritative. Only a private issuer can substitute the
//! approved public key for the missing root. TLS still verifies the handshake signature.

use std::fmt;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::verify_server_name;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, Error, SignatureScheme};
use rustls_platform_verifier::Verifier;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::relay::RelayHost;
use sidekicks_contracts::release_manifest::Sha256Hex;
use sidekicks_std::mutex_lock::lock;
use url::{Host, Url};
use x509_parser::parse_x509_certificate;
use x509_parser::time::ASN1Time;

use super::{Policy, RelayTls};

struct RelayVerifier {
    platform: Verifier,
    server: ServerName<'static>,
    host: RelayHost,
    tls: Arc<RelayTls>,
}

impl fmt::Debug for RelayVerifier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelayVerifier").finish_non_exhaustive()
    }
}

impl RelayTls {
    /// Shared configuration for HTTPS, WebSocket upgrade and a credential-free key check.
    pub(in crate::hosted_account) fn config(
        self: &Arc<Self>,
        url: &Url,
    ) -> Result<ClientConfig, Error> {
        let host = url
            .host_str()
            .and_then(|host| RelayHost::new(host.to_owned()))
            .ok_or_else(rejected)?;
        let builder = ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()?;
        let platform = Verifier::new(Arc::clone(builder.crypto_provider()))?;
        let verifier = RelayVerifier {
            platform,
            server: server_name(url)?,
            host,
            tls: Arc::clone(self),
        };
        let mut config = builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_no_client_auth();
        // A ticket must never reuse an authentication decision after an explicit key change.
        config.resumption = rustls::client::Resumption::disabled();
        Ok(config)
    }
}

pub(super) fn server_name(url: &Url) -> Result<ServerName<'static>, Error> {
    match url.host().ok_or_else(rejected)? {
        Host::Domain(domain) => {
            ServerName::try_from(domain.to_owned()).map_err(invalid_certificate)
        }
        Host::Ipv4(address) => Ok(address.into()),
        Host::Ipv6(address) => Ok(address.into()),
    }
}

fn rejected() -> Error {
    Error::InvalidCertificate(CertificateError::ApplicationVerificationFailure)
}

fn invalid_certificate(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::InvalidCertificate(CertificateError::Other(rustls::OtherError(Arc::new(error))))
}

fn check_leaf(
    leaf: &CertificateDer<'_>,
    parsed: &ParsedCertificate<'_>,
    name: &ServerName<'_>,
    now: UnixTime,
) -> Result<(), Error> {
    verify_server_name(parsed, name)?;
    let (_, cert) = parse_x509_certificate(leaf).map_err(invalid_certificate)?;
    let seconds = i64::try_from(now.as_secs()).map_err(invalid_certificate)?;
    if !cert
        .validity()
        .is_valid_at(ASN1Time::from_timestamp(seconds).map_err(invalid_certificate)?)
        || cert
            .key_usage()
            .map_err(invalid_certificate)?
            .is_some_and(|usage| !usage.value.digital_signature())
        || cert
            .extended_key_usage()
            .map_err(invalid_certificate)?
            .is_some_and(|usage| !usage.value.any && !usage.value.server_auth)
    {
        return Err(rejected());
    }
    Ok(())
}

impl ServerCertVerifier for RelayVerifier {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        name: &ServerName<'_>,
        ocsp: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        let platform = self
            .platform
            .verify_server_cert(leaf, intermediates, name, ocsp, now);
        // An HTTPS proxy has no claim on the destination's private trust.
        if name != &self.server {
            return platform;
        }
        let mut policy = lock(&self.tls.policy);
        match &*policy {
            Policy::Platform => return platform,
            Policy::FirstLink if platform.is_ok() => {
                *policy = Policy::Platform;
                return platform;
            }
            Policy::Private(_) if self.tls.refused() => return Err(rejected()),
            Policy::Private(_) | Policy::FirstLink => {}
        }
        let parsed = ParsedCertificate::try_from(leaf)?;
        let digest = Sha256::digest(parsed.subject_public_key_info().as_ref());
        let presented = Sha256Hex::new(base16ct::lower::encode_string(&digest))
            .expect("a SHA-256 digest is 64 lowercase hex digits");
        if let Policy::Private(key) = &*policy
            && *key != presented
        {
            self.tls.refused.send_replace(true);
            self.tls.record_refusal(self.host.clone(), key, &presented);
            return Err(rejected());
        }
        match platform {
            Ok(valid) => Ok(valid),
            Err(Error::InvalidCertificate(CertificateError::UnknownIssuer)) => {
                check_leaf(leaf, &parsed, name, now)?;
                // Only the first sign-in attempt can reach this branch without a pin.
                // This value is private to the attempt until sign-in commits.
                if matches!(*policy, Policy::FirstLink) {
                    *policy = Policy::Private(presented);
                }
                Ok(ServerCertVerified::assertion())
            }
            Err(error) => Err(error),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.platform
            .verify_tls12_signature(message, certificate, signature)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        certificate: &CertificateDer<'_>,
        signature: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        self.platform
            .verify_tls13_signature(message, certificate, signature)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.platform.supported_verify_schemes()
    }
}
