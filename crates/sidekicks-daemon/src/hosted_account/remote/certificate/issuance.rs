//! ACME account and DNS-01 order handling for one verified wildcard.
//! The relay receives only the proof for the machine's own DNS label.

use instant_acme::{
    Account, AuthorizationStatus, ChallengeType, Identifier, LetsEncrypt, NewAccount, NewOrder,
    OrderStatus, RetryPolicy,
};
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::machine::registration::{
    CertificateChallengeValue, MachineCertificateChallengeUpdate,
    MachineCertificateChallengeUpdateRequest, challenge_bytes,
};
use sidekicks_contracts::wire::base64::Base64Array;

use super::{Failure, Issued, PortCertificate, Registration, State};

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
                .map_err(|_| Failure::Renewal)?;
            return state.schedule(self.service.services.clock.now(), cert, &info, delay);
        }
        let issued = self.issue(&account, current).await?;
        let checked = issued.checked(self.zone, &self.service.services.clock)?;
        if checked.ends <= self.service.services.clock.now() {
            return Err(Failure::Certificate);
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
            .map_err(|_| Failure::Account)?
            .map_err(|_| Failure::Account)?;
        if let Some(existing) = store.read(&name).await.map_err(|_| Failure::Storage)? {
            let credentials =
                serde_json::from_str(existing.expose_secret()).map_err(|_| Failure::Storage)?;
            return builder
                .from_credentials(credentials)
                .await
                .map_err(|_| Failure::Account);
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
            .map_err(|_| Failure::Account)?;
        let value =
            SecretString::from(serde_json::to_string(&credentials).map_err(|_| Failure::Storage)?);
        store
            .write_verified(&name, &value)
            .await
            .map_err(|_| Failure::Storage)?;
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
            .map_err(|_| Failure::Order)?;
        {
            let mut authorizations = order.authorizations();
            let mut authorization = authorizations
                .next()
                .await
                .ok_or(Failure::Authorization)?
                .map_err(|_| Failure::Authorization)?;
            if authorization.identifier().to_string() != wildcard {
                return Err(Failure::Authorization);
            }
            match authorization.status {
                AuthorizationStatus::Valid => {}
                AuthorizationStatus::Pending => {
                    let mut challenge = authorization
                        .challenge(ChallengeType::Dns01)
                        .ok_or(Failure::Authorization)?;
                    let proof =
                        CertificateChallengeValue::new(challenge.key_authorization().dns_value())
                            .ok_or(Failure::Authorization)?;
                    self.publish(proof).await?;
                    challenge
                        .set_ready()
                        .await
                        .map_err(|_| Failure::Authorization)?;
                }
                _ => return Err(Failure::Authorization),
            }
        }
        let retries = RetryPolicy::default();
        if order.state().status != OrderStatus::Ready
            && order
                .poll_ready(&retries)
                .await
                .map_err(|_| Failure::Order)?
                != OrderStatus::Ready
        {
            return Err(Failure::Order);
        }
        let private = SecretString::from(order.finalize().await.map_err(|_| Failure::Order)?);
        let chain = order
            .poll_certificate(&retries)
            .await
            .map_err(|_| Failure::Order)?;
        Ok(Issued { chain, private })
    }

    async fn publish(&self, challenge_value: CertificateChallengeValue) -> Result<(), Failure> {
        let machine_id = self.grant.identity.machine_id.clone();
        let canonical =
            challenge_bytes(&machine_id, &challenge_value).map_err(|_| Failure::Authorization)?;
        let (signature, key) = self
            .service
            .services
            .identity
            .sign(canonical.as_bytes())
            .await
            .map_err(|_| Failure::Storage)?;
        if key != self.identity || self.grant.displaced() {
            return Err(Failure::Authorization);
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
            .map_err(|_| Failure::Authorization)?;
        Ok(())
    }
}
