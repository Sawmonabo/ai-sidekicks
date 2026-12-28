//! ACME account and DNS-01 order handling for one verified wildcard.
//! The relay receives only the proof for the machine's own DNS label.

use instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Error as AcmeError, Identifier, LetsEncrypt,
    NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::machine::registration::{
    CertificateChallengeValue, MachineCertificateChallengeUpdate,
    MachineCertificateChallengeUpdateRequest, challenge_bytes,
};
use sidekicks_contracts::wire::base64::Base64Array;
use sidekicks_ipc::redaction::RedactedError;
use sidekicks_store::database::stored_column::StoredJsonFault;

use super::{Failure, Issued, PortCertificate, Registration, Stage, State};

impl Registration<'_> {
    /// At a scheduled ARI check keep the same certificate. Issue only if
    /// absent, expired or due in the issuer's selected window.
    pub(super) async fn refresh(
        &self,
        state: &mut State,
        current: Option<&PortCertificate>,
    ) -> Result<(), Failure> {
        let account = self.account().await?;
        let now = self.service.services.clock.now();
        if let Some(cert) = current
            && now < cert.ends
            && state.renew.is_none_or(|renew| now < renew)
        {
            let (info, delay) = account
                .renewal_info(&cert.identifier()?)
                .await
                .map_err(|error| Stage::Renewal.issuer(error))?;
            return state.schedule(self.service.services.clock.now(), cert, &info, delay);
        }
        let issued = self.issue(&account, current).await?;
        let checked = issued.checked(self.zone, &self.service.services.clock)?;
        if checked.ends <= self.service.services.clock.now() {
            return Err(Stage::Certificate.into());
        }
        // Commit the replacement before fetching its first ARI window.
        state.issued = Some(issued);
        state.check = None;
        state.renew = None;
        Ok(())
    }

    async fn account(&self) -> Result<Account, Failure> {
        let name = format!("{}-account", self.name);
        let store = &self.service.services.keychain;
        // Building the HTTPS client can read the platform's root store.
        let builder = tokio::task::spawn_blocking(Account::builder)
            .await
            .map_err(|error| Stage::Account.caused_by(RedactedError::new(&error)))?
            .map_err(|error| Stage::Account.issuer(error))?;
        if let Some(existing) = store.read(&name).await? {
            let credentials = serde_json::from_str(existing.expose_secret())?;
            return builder
                .from_credentials(credentials)
                .await
                .map_err(|error| Stage::Account.issuer(error));
        }
        let (account, credentials) = builder
            .create(
                &NewAccount {
                    contact: &[],
                    terms_of_service_agreed: true,
                    only_return_existing: false,
                },
                LetsEncrypt::Production.url().to_owned(),
                None,
            )
            .await
            .map_err(|error| Stage::Account.issuer(error))?;
        let value = SecretString::from(serde_json::to_string(&credentials)?);
        store.write_verified(&name, &value).await?;
        Ok(account)
    }

    async fn issue(
        &self,
        account: &Account,
        current: Option<&PortCertificate>,
    ) -> Result<Issued, Failure> {
        let wildcard = format!("*.{}", self.zone.name());
        let names = [Identifier::Dns(wildcard.clone())];
        let mut request = NewOrder::new(&names);
        if let Some(current) = current {
            request = request.replaces(current.identifier()?);
        }
        let mut order = account
            .new_order(&request)
            .await
            .map_err(|error| Stage::Order.issuer(error))?;
        {
            let mut authorizations = order.authorizations();
            let mut authorization = authorizations
                .next()
                .await
                .ok_or(Stage::Authorization)?
                .map_err(|error| Stage::Authorization.issuer(error))?;
            if authorization.identifier().to_string() != wildcard {
                return Err(Stage::Authorization.into());
            }
            match authorization.status {
                AuthorizationStatus::Valid => {}
                AuthorizationStatus::Pending => {
                    let mut challenge = authorization
                        .challenge(ChallengeType::Dns01)
                        .ok_or(Stage::Authorization)?;
                    let proof =
                        CertificateChallengeValue::new(challenge.key_authorization().dns_value())
                            .ok_or(Stage::Authorization)?;
                    self.publish(proof).await?;
                    challenge
                        .set_ready()
                        .await
                        .map_err(|error| Stage::Authorization.issuer(error))?;
                }
                AuthorizationStatus::Invalid
                | AuthorizationStatus::Revoked
                | AuthorizationStatus::Expired
                | AuthorizationStatus::Deactivated => return Err(Stage::Authorization.into()),
            }
        }
        let retries = RetryPolicy::default();
        if order.state().status != OrderStatus::Ready
            && order
                .poll_ready(&retries)
                .await
                .map_err(|error| Stage::Order.issuer(error))?
                != OrderStatus::Ready
        {
            return Err(Stage::Order.into());
        }
        let private = SecretString::from(
            order
                .finalize()
                .await
                .map_err(|error| Stage::Order.issuer(error))?,
        );
        let chain = order
            .poll_certificate(&retries)
            .await
            .map_err(|error| Stage::Order.issuer(error))?;
        Ok(Issued { chain, private })
    }

    async fn publish(&self, challenge_value: CertificateChallengeValue) -> Result<(), Failure> {
        let machine_id = self.grant.identity.machine_id.clone();
        let canonical = challenge_bytes(&machine_id, &challenge_value)
            .map_err(|error| Stage::Authorization.caused_by(error))?;
        let (signature, key) = self
            .service
            .services
            .identity
            .sign(canonical.as_bytes())
            .await
            .map_err(|error| Stage::Storage.caused_by(RedactedError::new(&error)))?;
        if key != self.identity || self.grant.displaced() {
            return Err(Stage::Authorization.into());
        }
        self.service
            .signed_call::<MachineCertificateChallengeUpdate>(
                self.grant,
                MachineCertificateChallengeUpdateRequest {
                    machine_id,
                    challenge_value,
                    machine_signature: Base64Array::new(signature.to_bytes()),
                },
            )
            .await
            .map_err(|error| Stage::Authorization.caused_by(RedactedError::new(&error)))?;
        Ok(())
    }
}

impl Stage {
    // An ACME problem's text and subproblems can quote the DNS proof. Keep
    // the status or the local failure class without formatting an issuer reply.
    fn issuer(self, error: AcmeError) -> Failure {
        match error {
            AcmeError::Api(problem) => match problem.status {
                Some(status) => self.caused_by(format!("issuer returned status {status}")),
                None => self.caused_by("issuer refused the request"),
            },
            AcmeError::Json(error) => self.caused_by(StoredJsonFault::from(error)),
            AcmeError::Crypto
            | AcmeError::KeyRejected
            | AcmeError::Timeout(_)
            | AcmeError::Unsupported(_)
            | AcmeError::Str(_) => self.caused_by(error),
            AcmeError::Http(_) | AcmeError::Hyper(_) => self.caused_by("issuer connection failed"),
            AcmeError::InvalidUri(_) => self.caused_by("invalid issuer address"),
            AcmeError::Other(_) => self.caused_by("issuer client failed"),
            _ => self.caused_by("issuer operation failed"),
        }
    }
}
