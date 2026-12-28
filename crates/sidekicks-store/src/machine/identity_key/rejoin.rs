//! Confirmation can reach the issuer before the claimant receives its reply. Keep one
//! pending enrollment with the machine keys. Only verified account history can authorize its pins.

use std::borrow::Cow;

use ed25519_dalek::SigningKey;
use rusqlite::types::Value;
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::account::oauth::{
    MAX_EARLIER_PROPOSALS, OAuthEarlierProposals, RECOVERY_PAIR_BYTES,
};
use sidekicks_contracts::account::sign_in::AccountSelection;
use sidekicks_contracts::browser::SiteOrigin;
use sidekicks_contracts::device::{LinkPredecessor, PairingId};
use sidekicks_contracts::trust_statement::{
    ChannelPublicKey, MachineIdentityKey, TrustStatement, TrustStatementHash,
};
use tokio::sync::MutexGuard;
use x25519_dalek::StaticSecret;

use super::{
    CachedKeys, IdentityKeyError, KeyRole, MachineIdentity, MachineKeyStore, MachinePublicKeys,
    RecordedKeys, Resolved, public_keys,
};
use crate::credential_store::seed_item::{Seed, encode_seed, item_seed, random_seed};
use crate::database::statement::{
    StatementBindings, WriteStatement, nullable_text_binding, text_binding,
};
use crate::machine::registry::trust::{PriorEnrollment, TrustedSuffix};

/// Only the public halves can leave the store ahead of the sign-in decision.
pub struct Rejoin {
    /// Only this issuer may receive this pending proposal.
    pub origin: SiteOrigin,
    /// The invitation that already created this pair cannot create another.
    pub pairing: PairingId,
    /// The exact addition that must have been removed.
    pub previous: PriorEnrollment,
    /// The proposed keys, inactive until the signed enrollment is verified.
    pub keys: MachinePublicKeys,
    /// Only an authenticated recovery may select a previously proposed pair.
    pub earlier: Vec<MachinePublicKeys>,
}

impl Rejoin {
    /// The private link MAC covers the same predecessor both signers resolve.
    pub fn predecessor(&self) -> LinkPredecessor {
        match &self.previous.retained {
            Some(record) => LinkPredecessor::Retained {
                addition: record.addition.clone(),
            },
            None => LinkPredecessor::Unclaimed {
                identity_key: self.previous.keys.identity_key.clone(),
                channel_key: self.previous.keys.channel_key.clone(),
            },
        }
    }

    /// Encode the public halves for the flat pushed authorization form.
    pub fn earlier_proposals(&self) -> Option<OAuthEarlierProposals> {
        let mut pairs = Vec::with_capacity(self.earlier.len() * RECOVERY_PAIR_BYTES);
        let original = self
            .previous
            .retained
            .is_none()
            .then_some(&self.previous.keys);
        for pair in original.into_iter().chain(&self.earlier) {
            let (identity, channel) = halves(pair);
            pairs.extend_from_slice(identity);
            pairs.extend_from_slice(channel);
        }
        OAuthEarlierProposals::encode(&pairs)
    }
}

struct Candidate {
    origin: SiteOrigin,
    pairing: PairingId,
    identity: Seed,
    channel: Seed,
}

impl Candidate {
    fn keys(&self) -> MachinePublicKeys {
        public_keys(
            &Resolved::of_seed(&self.identity),
            &Resolved::of_seed(&self.channel),
        )
    }
}

struct Staged {
    previous: PriorEnrollment,
    candidates: Vec<Candidate>,
}

impl Staged {
    fn latest(&self, origin: &SiteOrigin) -> Option<&Candidate> {
        self.candidates
            .iter()
            .rev()
            .find(|item| &item.origin == origin)
    }

    fn proposal(self, origin: &SiteOrigin) -> Option<Rejoin> {
        let mut candidates = self.candidates.iter().filter(|item| &item.origin == origin);
        let latest = candidates.next_back()?;
        Some(Rejoin {
            origin: origin.clone(),
            pairing: latest.pairing.clone(),
            previous: self.previous,
            keys: latest.keys(),
            earlier: candidates.map(Candidate::keys).collect(),
        })
    }

    // Reserve room to recover every candidate through one pushed request.
    async fn propose(
        mut self,
        store: &MachineKeyStore,
        origin: &SiteOrigin,
        pairing: &PairingId,
    ) -> Result<Rejoin, IdentityKeyError> {
        if self.candidates.len() + usize::from(self.previous.retained.is_none())
            > MAX_EARLIER_PROPOSALS
            || self
                .candidates
                .iter()
                .any(|item| &item.origin == origin && &item.pairing == pairing)
        {
            return Err(IdentityKeyError::Changed);
        }
        self.candidates.push(Candidate {
            origin: origin.clone(),
            pairing: pairing.clone(),
            identity: random_seed()?,
            channel: random_seed()?,
        });
        store
            .keychain
            .write_verified(&store.stage_account(), &self.encode())
            .await?;
        self.proposal(origin).ok_or(IdentityKeyError::Changed)
    }

    fn encode(&self) -> SecretString {
        let pairings: Vec<_> = self
            .candidates
            .iter()
            .map(|item| (&item.origin, &item.pairing))
            .collect();
        let mut item = serde_json::to_string(&(&self.previous, pairings))
            .expect("public enrollment fields serialize");
        // Reserve before appending secrets so no allocation is released with seed bytes.
        item.reserve(self.candidates.len() * (RECOVERY_PAIR_BYTES * 2 + 2));
        for candidate in &self.candidates {
            item.push('\n');
            item.push_str(encode_seed(&candidate.identity).expose_secret());
            item.push(':');
            item.push_str(encode_seed(&candidate.channel).expose_secret());
        }
        SecretString::from(item)
    }

    fn decode(item: &SecretString) -> Option<Self> {
        let mut lines = item.expose_secret().split('\n');
        let (previous, pairings): (PriorEnrollment, Vec<(SiteOrigin, PairingId)>) =
            serde_json::from_str(lines.next()?).ok()?;
        if pairings.is_empty()
            || pairings.len() + usize::from(previous.retained.is_none()) > MAX_EARLIER_PROPOSALS + 1
        {
            return None;
        }
        let mut candidates = Vec::with_capacity(pairings.len());
        for (origin, pairing) in pairings {
            let (identity, channel) = lines.next()?.split_once(':')?;
            candidates.push(Candidate {
                origin,
                pairing,
                identity: item_seed(&SecretString::from(identity.to_owned()))?,
                channel: item_seed(&SecretString::from(channel.to_owned()))?,
            });
        }
        lines.next().is_none().then_some(Self {
            previous,
            candidates,
        })
    }
}

/// Which explicit action can create a proposal for this installation.
pub enum RejoinRequest<'a> {
    /// Recover an existing peer confirmation only.
    SignIn,
    /// A new invitation can use retained history. Otherwise try the installed pair first.
    Link(&'a PairingId),
    /// The installed pair itself was refused on this still-unused invitation.
    FirstRetired(&'a PairingId),
}

/// Keep first-link items locked until the issuer, account, history and pins commit.
pub struct OpeningPins<'a> {
    store: &'a MachineKeyStore,
    cached: MutexGuard<'a, CachedKeys>,
    candidate: Candidate,
    pub(in crate::machine) write: WriteStatement,
}

impl OpeningPins<'_> {
    pub(in crate::machine) async fn finish(mut self) {
        // The account is durable. Leave the candidate for the next key read on failure.
        if let Err(error) = self.store.install(&mut self.cached, &self.candidate).await {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "the committed machine keys need another credential store write"
            );
        }
    }
}

impl MachineIdentity {
    /// Retire proposals only after this computer's confirmed account deletion commits.
    /// A committed account superseded any unclaimed first links. An interrupted
    /// installation with its new pins still needs the staged keys.
    pub async fn forget_deleted_rejoin(
        &self,
        deleted: &AccountSelection,
    ) -> Result<(), IdentityKeyError> {
        let store = &self.store;
        let _held = store.keys.lock().await;
        if let Some(staged) = store.staged().await?
            && staged
                .previous
                .retained
                .as_ref()
                .is_none_or(|prior| &prior.account == deleted)
            && staged.previous.machine_id == store.machine_id
        {
            let (identity, channel) = halves(&staged.previous.keys);
            if store.read_pin(KeyRole::Identity).await?.as_ref() == Some(identity)
                && store.read_pin(KeyRole::Channel).await?.as_ref() == Some(channel)
            {
                store.keychain.remove(&store.stage_account()).await?;
            }
        }
        Ok(())
    }

    /// Only an explicit link creates a candidate. An ordinary sign-in can recover an
    /// existing one. Refuse an intervening change of either installed key.
    pub async fn rejoin(
        &self,
        previous: Option<PriorEnrollment>,
        origin: &SiteOrigin,
        request: RejoinRequest<'_>,
    ) -> Result<Option<Rejoin>, IdentityKeyError> {
        let store = &self.store;
        let mut cached = store.keys.lock().await;
        let identity = store.resolve::<SigningKey>(&mut cached).await?;
        let channel = store.resolve::<StaticSecret>(&mut cached).await?;
        let installed = public_keys(&identity, &channel);
        let mut pending = store.staged().await?;
        if pending
            .as_ref()
            .is_some_and(|item| item.previous.keys != installed)
        {
            // A stop after both items were saved can leave their duplicate behind.
            // A later passkey mint can also supersede an unconfirmed proposal.
            store.keychain.remove(&store.stage_account()).await?;
            pending = None;
        }
        let Some(previous) = previous else {
            return Ok(None);
        };
        if previous.machine_id != store.machine_id || previous.keys != installed {
            return Err(IdentityKeyError::Changed);
        }
        if let Some(retained) = &previous.retained {
            if &retained.account.expected_relay_origin != origin {
                return Err(IdentityKeyError::Changed);
            }
            // A committed enrollment at the winning issuer supersedes first-link
            // residue. A retained account requires a distinct verified successor.
            if let Some(staged) = &pending
                && staged.previous.machine_id == previous.machine_id
                && staged.previous.retained.as_ref().is_none_or(|old| {
                    old.addition != retained.addition
                        && old.account.expected_relay_origin
                            == retained.account.expected_relay_origin
                        && old.account.expected_user_id != retained.account.expected_user_id
                })
            {
                store.keychain.remove(&store.stage_account()).await?;
                pending = None;
            }
        }
        let staged = match pending {
            Some(staged) if staged.previous == previous => staged,
            Some(_) if previous.retained.is_none() || matches!(request, RejoinRequest::SignIn) => {
                return Ok(None);
            }
            Some(_) => return Err(IdentityKeyError::Changed),
            None => Staged {
                previous,
                candidates: Vec::new(),
            },
        };
        let pairing = match request {
            RejoinRequest::SignIn => return Ok(staged.proposal(origin)),
            RejoinRequest::Link(id) if staged.previous.retained.is_some() => id,
            RejoinRequest::FirstRetired(id) if staged.previous.retained.is_none() => id,
            RejoinRequest::Link(_) | RejoinRequest::FirstRetired(_) => return Ok(None),
        };
        if staged.latest(origin).is_some() {
            return Ok(staged.proposal(origin));
        }
        staged.propose(store, origin, pairing).await.map(Some)
    }

    /// Only a new explicit pairing may request one successor after its precise refusal.
    /// No earlier candidate is lost if the issuer's report proves false.
    pub async fn next_rejoin(
        &self,
        current: &Rejoin,
        pairing: &PairingId,
    ) -> Result<Rejoin, IdentityKeyError> {
        let store = &self.store;
        let mut cached = store.keys.lock().await;
        let identity = store.resolve::<SigningKey>(&mut cached).await?;
        let channel = store.resolve::<StaticSecret>(&mut cached).await?;
        let staged = store.staged().await?.ok_or(IdentityKeyError::Lost)?;
        if staged.previous != current.previous
            || staged
                .latest(&current.origin)
                .is_none_or(|item| item.keys() != current.keys)
            || staged.previous.machine_id != store.machine_id
            || current.previous.keys != public_keys(&identity, &channel)
        {
            return Err(IdentityKeyError::Changed);
        }
        staged.propose(store, &current.origin, pairing).await
    }

    /// Commit a verified retained rejoin, or return the locked pins to include in the
    /// first sign-in transaction. Recheck the old items and exact selected pair.
    pub async fn install_rejoin(
        &self,
        rejoin: &Rejoin,
        account: &AccountSelection,
        suffix: &mut TrustedSuffix,
    ) -> Result<Option<OpeningPins<'_>>, IdentityKeyError> {
        let store = &self.store;
        let mut cached = store.keys.lock().await;
        let staged = store.staged().await?.ok_or(IdentityKeyError::Lost)?;
        if staged.previous != rejoin.previous
            || staged
                .latest(&rejoin.origin)
                .is_none_or(|item| item.keys() != rejoin.keys)
            || staged.previous.machine_id != store.machine_id
        {
            return Err(IdentityKeyError::Changed);
        }
        if account.expected_relay_origin != rejoin.origin
            || rejoin.previous.retained.is_some() != suffix.after.is_some()
            || rejoin
                .previous
                .retained
                .as_ref()
                .is_some_and(|prior| &prior.account != account)
        {
            return Err(IdentityKeyError::Changed);
        }
        // Recheck both public halves against the very addition committed with the pins.
        let verified = suffix
            .statements
            .iter()
            .rev()
            .find_map(|statement| match statement {
                TrustStatement::MachineAdded {
                    machine_id,
                    identity_key,
                    channel_key,
                    ..
                } if machine_id == &store.machine_id => Some(MachinePublicKeys {
                    identity_key: identity_key.clone(),
                    channel_key: channel_key.clone(),
                }),
                TrustStatement::DeviceLinked { .. }
                | TrustStatement::DeviceRenamed { .. }
                | TrustStatement::DeviceRevoked { .. }
                | TrustStatement::AccountPasskeyAdded { .. }
                | TrustStatement::AccountPasskeyRemoved { .. }
                | TrustStatement::MachineAdded { .. }
                | TrustStatement::MachineRenamed { .. }
                | TrustStatement::MachineRemoved { .. } => None,
            })
            .ok_or(IdentityKeyError::Changed)?;
        let candidate = staged
            .candidates
            .into_iter()
            .rev()
            .find(|item| item.origin == rejoin.origin && item.keys() == verified)
            .ok_or(IdentityKeyError::Changed)?;
        let read = |item: Option<SecretString>| {
            item.as_ref()
                .and_then(item_seed)
                .ok_or(IdentityKeyError::Changed)
        };
        let identity = read(store.keychain.read(&store.identity_account).await?)?;
        let channel = read(store.keychain.read(&store.channel_account).await?)?;
        if public_keys(&Resolved::of_seed(&identity), &Resolved::of_seed(&channel))
            != rejoin.previous.keys
        {
            return Err(IdentityKeyError::Changed);
        }
        // Both new pins land together before either active item changes. If interrupted,
        // the next read accepts only the staged pair selected by these pins.
        let (old_identity, old_channel) = halves(&rejoin.previous.keys);
        let (new_identity, new_channel) = halves(&verified);
        let write = WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE local_machine SET identity_public_key = @identity,
                     channel_public_key = @channel
                     WHERE machine_id = @machine AND identity_public_key = @oldIdentity
                     AND channel_public_key = @oldChannel
                     AND ((@head IS NULL AND NOT EXISTS (SELECT 1 FROM trust_statements))
                       OR @head = (SELECT t.statement_hash FROM trust_statements t
                         JOIN hosted_account h ON t.relay_origin = h.relay_origin
                         WHERE h.singleton = 1 AND h.user_id IS NULL AND h.relay_origin = @origin
                         AND t.user_id = @user ORDER BY t.position DESC LIMIT 1))",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@machine", store.machine_id.as_str()),
                nullable_text_binding(
                    "@head",
                    suffix.after.as_ref().map(TrustStatementHash::as_str),
                ),
                text_binding("@origin", account.expected_relay_origin.as_str()),
                text_binding("@user", account.expected_user_id.text().as_str()),
                (
                    Cow::Borrowed("@oldIdentity"),
                    Value::Blob(old_identity.to_vec()),
                ),
                (
                    Cow::Borrowed("@oldChannel"),
                    Value::Blob(old_channel.to_vec()),
                ),
                (
                    Cow::Borrowed("@identity"),
                    Value::Blob(new_identity.to_vec()),
                ),
                (Cow::Borrowed("@channel"), Value::Blob(new_channel.to_vec())),
            ]),
            expected_row_count: Some(1),
        };
        if suffix.after.is_none() {
            *cached = CachedKeys::default();
            return Ok(Some(OpeningPins {
                store,
                cached,
                candidate,
                write,
            }));
        }
        let mut writes = vec![write];
        suffix.append_rejoin(&mut writes, account);
        store.writer.write(writes).await?;
        store.install(&mut cached, &candidate).await?;
        Ok(None)
    }
}

fn halves(keys: &MachinePublicKeys) -> (&[u8; 32], &[u8; 32]) {
    let MachineIdentityKey::Ed25519 {
        public_key: identity,
    } = &keys.identity_key;
    let ChannelPublicKey::X25519 {
        public_key: channel,
    } = &keys.channel_key;
    (identity.as_bytes(), channel.as_bytes())
}

impl MachineKeyStore {
    fn stage_account(&self) -> String {
        format!("rejoin-{}", self.machine_id.as_str())
    }

    async fn staged(&self) -> Result<Option<Staged>, IdentityKeyError> {
        self.keychain
            .read(&self.stage_account())
            .await?
            .map(|item| Staged::decode(&item).ok_or(IdentityKeyError::Changed))
            .transpose()
    }

    pub(super) async fn finish_rejoin(
        &self,
        cached: &mut CachedKeys,
    ) -> Result<bool, IdentityKeyError> {
        let Some(staged) = self.staged().await? else {
            return Ok(false);
        };
        if staged.previous.machine_id != self.machine_id {
            return Ok(false);
        }
        let identity = self.read_pin(KeyRole::Identity).await?;
        let channel = self.read_pin(KeyRole::Channel).await?;
        let Some(candidate) = staged.candidates.iter().rev().find(|item| {
            let keys = item.keys();
            let (signing, transport) = halves(&keys);
            identity.as_ref() == Some(signing) && channel.as_ref() == Some(transport)
        }) else {
            return Ok(false);
        };
        self.install(cached, candidate).await?;
        Ok(true)
    }

    async fn install(
        &self,
        cached: &mut CachedKeys,
        staged: &Candidate,
    ) -> Result<(), IdentityKeyError> {
        *cached = CachedKeys::default();
        let result = self.write_pair(&staged.identity, &staged.channel).await;
        self.record(RecordedKeys::Both, result.as_ref().map(|_| ()));
        let (identity, channel) = result?;
        cached.hold(identity, channel);
        self.keychain.remove(&self.stage_account()).await?;
        Ok(())
    }
}
