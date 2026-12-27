//! An unspent authorization request. Only the service's pushed fields supply the destination,
//! the machine details shown to the person and the statement the passkey will sign.

use jiff::Timestamp;
use serde::Deserialize;
use serde_with::serde_as;
use sidekicks_contracts::account::oauth::{OAuth32ByteValue, OAuthRequestUri};
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::trust::canonical::statement_hash;
use sidekicks_contracts::trust_statement::{
    ChallengeNonce, ChannelPublicKey, MachineAddedKind, MachineIdentityKey, PasskeyId,
    PlatformDescription, TrustName, TrustStatementHash, UnsignedMachineAddedStatement,
};
use sidekicks_contracts::webauthn::ceremony::{UserEntity, UserHandle};
use sidekicks_contracts::wire::base64::Base64Array;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::text::FreeFormText;
use url::Url;

use crate::account::RouteOutcome;
use crate::account::webauthn::challenge::{
    Ceremony, ChallengeBinding, ChallengeOwner, IssuedChallenge, issue_challenge, read_random_bytes,
};
use crate::account_store::{AccountStore, AccountStoreError, ChainHead, SqlValue, read_chain_head};
use crate::server::router::ControlPlaneRefusal;

/// What the request would do on the account as it stands.
#[derive(Clone, Copy, PartialEq, Eq, strum::AsRefStr)]
pub(crate) enum Action {
    /// The first sign-in on an empty deployment.
    Create,
    /// This machine is enrolled under its current key.
    SignIn,
    /// A machine joins with a passkey.
    Add,
    /// The person must approve replacing a previously enrolled key.
    Replace,
}

/// A live sign-in and any passkey work the page has started on it.
#[serde_as]
#[derive(Deserialize)]
pub(crate) struct PendingRequest {
    #[serde(skip)]
    head: Option<ChainHead>,
    #[serde_as(as = "Option<serde_with::Bytes>")]
    enrolled_key: Option<Vec<u8>>,
    /// The name the person will see.
    pub(crate) machine_name: TrustName,
    /// The machine's platform.
    pub(crate) platform: PlatformDescription,
    /// When the service sent the request, in Unix seconds.
    pub(crate) created_at: i64,
    /// The source the edge saw when the service pushed the request.
    pub(crate) source_address: String,
    /// The account that holds this machine, absent at creation.
    pub(crate) user_id: Option<String>,
    /// The user handle issued before registration.
    pub(crate) pending_identity_ref: Option<UserHandle>,
    /// The name supplied at registration.
    pub(crate) pending_display_name: Option<FreeFormText<{ usize::MAX }>>,
    /// The one credential allowed to answer the creation challenge.
    pub(crate) pending_credential: Option<PasskeyId>,
    /// The nonce binding the challenge to the machine's sign-in or statement.
    pub(crate) challenge_nonce: Option<ChallengeNonce>,
    /// The unsigned statement the relay made at options issue.
    pub(crate) machine_added: Option<String>,
    /// The service's S256 challenge.
    pub(crate) code_challenge: OAuth32ByteValue,
    machine_id: MachineId,
    #[serde_as(as = "serde_with::Bytes")]
    identity_public_key: Vec<u8>,
    #[serde_as(as = "serde_with::Bytes")]
    channel_public_key: Vec<u8>,
    previous_enrollment: Option<TrustStatementHash>,
    state: OAuth32ByteValue,
    redirect_uri: String,
}

impl PendingRequest {
    /// Reads only a live, unapproved request with the current account and machine in one step.
    pub(crate) fn read<S: AccountStore>(
        store: &S,
        uri: &OAuthRequestUri,
        now: Timestamp,
    ) -> Result<Option<Self>, AccountStoreError> {
        let mut rows: Vec<Self> = store.query(
            "SELECT r.machine_id, r.machine_name, r.identity_public_key, r.channel_public_key, \
             r.platform, r.source_address, r.created_at, r.state, r.redirect_uri, r.code_challenge, \
             r.previous_enrollment, \
             r.pending_identity_ref, r.pending_display_name, r.pending_credential, \
             r.challenge_nonce, r.machine_added, u.id AS user_id, \
             m.public_key AS enrolled_key \
             FROM authorization_requests r LEFT JOIN users u ON TRUE \
             LEFT JOIN machines m ON m.machine_id = r.machine_id AND m.user_id = u.id \
             WHERE r.request_uri = ?1 AND r.expires_at > ?2 AND r.approved_user_id IS NULL LIMIT 1",
            &[SqlValue::Text(uri.as_str().to_owned()), SqlValue::Integer(now.as_second())],
        )?;
        let Some(mut row) = rows.pop() else {
            return Ok(None);
        };
        if let Some(user) = &row.user_id {
            row.head = read_chain_head(store, user, row.machine_id.as_str())?;
        }
        if row.previous_enrollment.is_some() && row.action() != Action::SignIn {
            return Ok(None);
        }
        Ok(Some(row))
    }

    /// Before the first opening only the token grant records the machine. Once the chain
    /// opens a grant that never made it onto the chain needs a fresh addition.
    pub(crate) fn action(&self) -> Action {
        if self.user_id.is_none() {
            return Action::Create;
        }
        let key = match &self.head {
            Some(head) => head
                .machine_key
                .as_ref()
                .map(|MachineIdentityKey::Ed25519 { public_key }| public_key.as_bytes().as_slice()),
            None => self.enrolled_key.as_deref(),
        };
        match key {
            None => Action::Add,
            Some(key) if key == self.identity_public_key.as_slice() => Action::SignIn,
            Some(_) => Action::Replace,
        }
    }

    /// The admitted return address with the result and both parameters the listener checks.
    pub(crate) fn redirect(&self, issuer: &str, code: Option<&str>) -> Url {
        let mut address = Url::parse(&self.redirect_uri).expect("the pushed address was admitted");
        let mut query = address.query_pairs_mut();
        if let Some(code) = code {
            query.append_pair("code", code);
        } else {
            let reason = if self.action() == Action::Replace {
                "machineKeyChanged"
            } else {
                "declined"
            };
            query
                .append_pair("error", "access_denied")
                .append_pair("error_description", reason);
        }
        query
            .append_pair("state", self.state.as_str())
            .append_pair("iss", issuer);
        drop(query);
        address
    }

    fn machine_statement(
        &self,
        previous_hash: TrustStatementHash,
        now: Timestamp,
    ) -> UnsignedMachineAddedStatement {
        let key = |bytes: &[u8]| {
            Base64Array::new(
                bytes
                    .try_into()
                    .expect("the pushed public key holds 32 bytes"),
            )
        };
        UnsignedMachineAddedStatement {
            kind: MachineAddedKind::Value,
            previous_hash: Some(previous_hash),
            issued_at: WireInstant::from_timestamp(now).expect("the clock reads a four-digit year"),
            machine_id: self.machine_id.clone(),
            identity_key: MachineIdentityKey::Ed25519 {
                public_key: key(&self.identity_public_key),
            },
            channel_key: ChannelPublicKey::X25519 {
                public_key: key(&self.channel_public_key),
            },
            name: self.machine_name.clone(),
        }
    }
}

/// Reserves the name and a fresh handle solely for this account creation. Starting over
/// invalidates any first-passkey challenge issued under the previous handle.
pub(in crate::account) fn start_creation<S: AccountStore>(
    store: &S,
    uri: &OAuthRequestUri,
    name: FreeFormText<{ usize::MAX }>,
    now: Timestamp,
) -> RouteOutcome<UserEntity> {
    if !PendingRequest::read(store, uri, now)?.is_some_and(|row| row.action() == Action::Create) {
        return Ok(Err(ControlPlaneRefusal::refuse_expired_request()));
    }
    let id = UserHandle::encode(&read_random_bytes()?).expect("32 bytes fit a user handle");
    store.execute(
        "DELETE FROM webauthn_challenges WHERE request_uri = ?1",
        &[SqlValue::Text(uri.as_str().to_owned())],
    )?;
    store.execute(
        "UPDATE authorization_requests SET pending_identity_ref = ?2, pending_display_name = ?3, \
         pending_credential = NULL, challenge_nonce = NULL, machine_added = NULL \
         WHERE request_uri = ?1",
        &[
            SqlValue::Text(uri.as_str().to_owned()),
            SqlValue::Text(id.as_str().to_owned()),
            SqlValue::Text(name.as_str().to_owned()),
        ],
    )?;
    Ok(Ok(UserEntity {
        id,
        name: name.clone(),
        display_name: name,
    }))
}

/// Issues a page's assertion challenge and keeps its binding out of the browser. Before the
/// first chain opening, a fresh sign-in can recover an interrupted creation's passkey proof.
pub(in crate::account) fn issue_page_challenge<S: AccountStore>(
    store: &S,
    uri: &OAuthRequestUri,
    credential: Option<&PasskeyId>,
    now: Timestamp,
) -> RouteOutcome<IssuedChallenge> {
    let expired = || Ok(Err(ControlPlaneRefusal::refuse_expired_request()));
    let Some(row) = PendingRequest::read(store, uri, now)? else {
        return expired();
    };
    let head = match (&row.user_id, credential) {
        (None, Some(_)) if row.pending_identity_ref.is_some() => None,
        (Some(_), None) => row.head.as_ref().map(|head| head.hash.clone()),
        (None, _) | (Some(_), Some(_)) => return expired(),
    };
    let needs_opening = head.is_none();
    let statement = head
        .filter(|_| row.action() != Action::SignIn)
        .map(|hash| row.machine_statement(hash, now));
    let hash = statement.as_ref().map(statement_hash);
    let binding = if needs_opening {
        Some(ChallengeBinding::FirstPasskey(&row.code_challenge))
    } else {
        hash.as_ref().map(ChallengeBinding::Statement)
    };
    let mut issued = issue_challenge(
        store,
        Ceremony::Authentication,
        ChallengeOwner::Page(uri),
        binding,
        now,
    )?;
    store.execute(
        "UPDATE authorization_requests SET challenge_nonce = ?2, pending_credential = ?3, \
         machine_added = ?4 WHERE request_uri = ?1",
        &[
            SqlValue::Text(uri.as_str().to_owned()),
            issued.nonce.take().map_or(SqlValue::Null, |nonce| {
                SqlValue::Text(nonce.as_str().to_owned())
            }),
            credential.map_or(SqlValue::Null, |id| SqlValue::Text(id.as_str().to_owned())),
            statement
                .as_ref()
                .map(serde_json::to_string)
                .transpose()
                .map_err(AccountStoreError::from)?
                .map_or(SqlValue::Null, SqlValue::Text),
        ],
    )?;
    Ok(Ok(issued))
}
