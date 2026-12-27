//! A passkey can sign a device addition during the same verified sign-in.
//! The one-use challenge holds the unsigned statement, nonce and proof key.
//! The client receives just the predecessor it needs to check the challenge.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::account::oauth::OAuth32ByteValue;
use sidekicks_contracts::device::link::proof::valid_keys;
use sidekicks_contracts::device::{AppVersion, LinkHost, LinkRecipient};
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::trust_statement::{
    ChallengeNonce, DeviceLinkedKind, DeviceLinkedStatement, TrustStatement, TrustStatementHash,
    UnsignedDeviceLinkedStatement,
};
use sidekicks_contracts::webauthn::ceremony::{AuthenticationResponse, PasskeyDeviceLink};

use super::{PasskeyHolder, statement_signature};
use crate::account::RouteOutcome;
use crate::account::devices::Changes;
use crate::account::link::register_device;
use crate::account::settings::AccountSettings;
use crate::account::statement_chain::{append_verified, head, verify_chain};
use crate::account::token::issuer::FamilyOwner;
use crate::account::webauthn::challenge::{
    Ceremony, ChallengeBinding, ChallengeOwner, IssuedChallenge, issue_challenge,
};
use crate::account::webauthn::verifier::{PasskeyVerifier, VerifierError};
use crate::account_store::{AccountStore, AccountStoreError, SqlValue, list_chain};
use crate::server::router::ControlPlaneRefusal;

#[derive(Serialize, Deserialize)]
struct Proposal {
    statement: UnsignedDeviceLinkedStatement,
    nonce: ChallengeNonce,
    proof_key: OAuth32ByteValue,
    version: AppVersion,
    kind: LinkHost,
}

/// The proposed enrollment with the current history of the passkey's owner.
pub(super) struct Pending {
    proposal: Proposal,
    history: Vec<TrustStatement>,
}

/// Verified against the chain. Its predecessor must still be current at commit.
pub(super) struct Enrollment {
    statement: DeviceLinkedStatement,
    version: AppVersion,
    kind: LinkHost,
}

/// A deployment has one account. No account id or credential is taken from
/// the proposed link or revealed in the options reply.
pub(super) fn issue(
    store: &impl AccountStore,
    request: PasskeyDeviceLink,
    now: Timestamp,
) -> RouteOutcome<(IssuedChallenge, TrustStatementHash)> {
    #[derive(Deserialize)]
    struct Owner {
        id: String,
    }
    let users = store.query::<Owner>("SELECT id FROM users LIMIT 2", &[])?;
    let [owner] = users.as_slice() else {
        return Ok(Err(ControlPlaneRefusal::refuse_statement()));
    };
    let Some(previous) = head(store, &owner.id)? else {
        return Ok(Err(ControlPlaneRefusal::refuse_statement()));
    };
    if request.kind == LinkHost::Desktop
        || !valid_keys(
            &LinkRecipient::Device {
                device_id: request.device_id.clone(),
            },
            &request.identity_key,
            &request.channel_key,
        )
    {
        return Ok(Err(ControlPlaneRefusal::refuse_statement()));
    }
    let statement = UnsignedDeviceLinkedStatement {
        kind: DeviceLinkedKind::Value,
        previous_hash: previous.clone(),
        issued_at: request.issued_at,
        device_id: request.device_id,
        identity_key: request.identity_key,
        channel_key: request.channel_key,
        name: request.name,
        platform: request.platform,
    };
    let issued = issue_challenge(
        store,
        Ceremony::Authentication,
        ChallengeOwner::Authentication,
        Some(ChallengeBinding::Statement(&statement_hash(&statement))),
        now,
    )?;
    let proposal = Proposal {
        statement,
        nonce: issued
            .nonce
            .clone()
            .expect("a statement challenge has a nonce"),
        proof_key: request.proof_key_thumbprint,
        version: request.app_version,
        kind: request.kind,
    };
    store.execute(
        "UPDATE webauthn_challenges SET pending_link = ?2, link_user_id = ?3 \
         WHERE challenge = ?1",
        &[
            SqlValue::Text(issued.challenge.as_str().to_owned()),
            SqlValue::Text(serde_json::to_string(&proposal).map_err(AccountStoreError::from)?),
            SqlValue::Text(owner.id.clone()),
        ],
    )?;
    Ok(Ok((issued, previous)))
}

/// Only an enrollment reads the chain. Plain sign-in and page challenges keep
/// their original authorization and never enroll a caller.
pub(super) fn read(
    store: &impl AccountStore,
    challenge: &str,
    holder: Option<&PasskeyHolder>,
) -> Result<Option<Pending>, AccountStoreError> {
    #[derive(Deserialize)]
    struct Row {
        pending_link: String,
        link_user_id: String,
    }
    let Some(holder) = holder else {
        return Ok(None);
    };
    let Some(row) = store
        .query::<Row>(
            "SELECT pending_link, link_user_id FROM webauthn_challenges \
             WHERE challenge = ?1 AND pending_link IS NOT NULL",
            &[SqlValue::Text(challenge.to_owned())],
        )?
        .pop()
    else {
        return Ok(None);
    };
    Ok(Some(Pending {
        proposal: serde_json::from_str(&row.pending_link)?,
        history: if row.link_user_id == holder.credential.user_id {
            list_chain(store, &row.link_user_id)?
        } else {
            Vec::new()
        },
    }))
}

impl Pending {
    pub(super) async fn verify(
        self,
        verifier: &impl PasskeyVerifier,
        settings: &AccountSettings,
        response: &AuthenticationResponse,
        jkt: &str,
    ) -> Result<Option<Enrollment>, VerifierError> {
        let Proposal {
            statement,
            nonce,
            proof_key,
            version,
            kind,
        } = self.proposal;
        if jkt != proof_key.as_str() {
            return Ok(None);
        }
        let Some(signature) = statement_signature(response, &nonce) else {
            return Ok(None);
        };
        let statement = statement.sign(signature);
        let mut chain = self.history;
        chain.push(statement.clone().into());
        if !verify_chain(verifier, settings, &chain).await? {
            return Ok(None);
        }
        Ok(Some(Enrollment {
            statement,
            version,
            kind,
        }))
    }
}

impl Enrollment {
    pub(super) fn commit<'a>(
        &'a self,
        store: &impl AccountStore,
        changes: &mut Changes,
        user: &str,
        now: Timestamp,
    ) -> Result<Option<FamilyOwner<'a>>, AccountStoreError> {
        let previous = &self.statement.previous_hash;
        if head(store, user)?.as_ref() != Some(previous) {
            return Ok(None);
        }
        let Some(owner) =
            register_device(store, user, &self.statement, self.kind, &self.version, now)?
        else {
            return Ok(None);
        };
        append_verified(
            store,
            changes,
            user,
            Some(previous.clone()),
            &[self.statement.clone().into()],
        )?;
        Ok(Some(owner))
    }
}
