//! Common leaf checks for an HTTPS key pin and the certificate shown to its operator.
//! A valid leaf alone does not establish trust in the issuer or the connection.

use std::sync::Arc;

use sha2::{Digest as _, Sha256};
use tokio_rustls::rustls::client::verify_server_name;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::server::ParsedCertificate;
use tokio_rustls::rustls::{CertificateError, Error, OtherError};
use x509_parser::parse_x509_certificate;
use x509_parser::time::ASN1Time;

/// An end entity certificate, keeping its original bytes and the parsed key together.
pub struct ServerLeaf<'a> {
    der: &'a CertificateDer<'a>,
    parsed: ParsedCertificate<'a>,
}

impl<'a> ServerLeaf<'a> {
    /// Refuse a leaf the TLS library cannot parse.
    pub fn parse(der: &'a CertificateDer<'a>) -> Result<Self, Error> {
        Ok(Self {
            der,
            parsed: ParsedCertificate::try_from(der)?,
        })
    }

    /// SHA-256 of the DER subject public key info, independent of certificate renewal.
    pub fn spki_digest(&self) -> [u8; 32] {
        Sha256::digest(self.parsed.subject_public_key_info().as_ref()).into()
    }

    /// Check the exact host, current validity and permitted uses for a TLS server.
    pub fn check(&self, name: &ServerName<'_>, now: UnixTime) -> Result<(), Error> {
        verify_server_name(&self.parsed, name)?;
        let (_, cert) = parse_x509_certificate(self.der).map_err(invalid)?;
        let seconds = i64::try_from(now.as_secs()).map_err(invalid)?;
        if !cert
            .validity()
            .is_valid_at(ASN1Time::from_timestamp(seconds).map_err(invalid)?)
            || cert
                .key_usage()
                .map_err(invalid)?
                .is_some_and(|usage| !usage.value.digital_signature())
            || cert
                .extended_key_usage()
                .map_err(invalid)?
                .is_some_and(|usage| !usage.value.any && !usage.value.server_auth)
        {
            return Err(Error::InvalidCertificate(
                CertificateError::ApplicationVerificationFailure,
            ));
        }
        Ok(())
    }
}

fn invalid(error: impl std::error::Error + Send + Sync + 'static) -> Error {
    Error::InvalidCertificate(CertificateError::Other(OtherError(Arc::new(error))))
}
