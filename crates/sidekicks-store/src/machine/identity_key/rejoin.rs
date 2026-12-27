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
use sidekicks_contracts::device::PairingId;
use sidekicks_contracts::trust_statement::{ChannelPublicKey, MachineIdentityKey, TrustStatement};
use x25519_dalek::StaticSecret;

use super::{
    CachedKeys, IdentityKeyError, KeyRole, MachineIdentity, MachineKeyStore, MachinePublicKeys,
    RecordedKeys, Resolved, public_keys,
};
use crate::credential_store::seed_item::{Seed, encode_seed, item_seed, random_seed};
use crate::database::statement::{StatementBindings, WriteStatement, text_binding};
use crate::machine::registry::trust::{PriorEnrollment, TrustedSuffix};

/// Only the public halves can leave the store ahead of the sign-in decision.
pub struct Rejoin {
    /// The exact addition that must have been removed.
    pub previous: PriorEnrollment,
    /// The proposed keys, inactive until the signed enrollment is verified.
    pub keys: MachinePublicKeys,
    /// Only an authenticated recovery may select a previously proposed pair.
    pub earlier: Vec<MachinePublicKeys>,
}

impl Rejoin {
    /// Encode the public halves for the flat pushed authorization form.
    pub fn earlier_proposals(&self) -> Option<OAuthEarlierProposals> {
        let mut pairs = Vec::with_capacity(self.earlier.len() * RECOVERY_PAIR_BYTES);
        for pair in &self.earlier {
            let (identity, channel) = halves(pair);
            pairs.extend_from_slice(identity);
            pairs.extend_from_slice(channel);
        }
        OAuthEarlierProposals::encode(&pairs)
    }
}

struct Candidate {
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
    fn latest(&self) -> &Candidate {
        self.candidates
            .last()
            .expect("a staged enrollment has a candidate")
    }

    fn proposal(self) -> Rejoin {
        let mut keys = self.candidates.iter().map(Candidate::keys);
        let current = keys
            .next_back()
            .expect("a staged enrollment has a candidate");
        Rejoin {
            previous: self.previous,
            keys: current,
            earlier: keys.collect(),
        }
    }

    // Reserve room to recover every candidate through one pushed request.
    async fn propose(
        mut self,
        store: &MachineKeyStore,
        pairing: &PairingId,
    ) -> Result<Rejoin, IdentityKeyError> {
        if self.candidates.len() > MAX_EARLIER_PROPOSALS
            || self.candidates.iter().any(|item| &item.pairing == pairing)
        {
            return Err(IdentityKeyError::Changed);
        }
        self.candidates.push(Candidate {
            pairing: pairing.clone(),
            identity: random_seed()?,
            channel: random_seed()?,
        });
        store
            .keychain
            .write_verified(&store.stage_account(), &self.encode())
            .await?;
        Ok(self.proposal())
    }

    fn encode(&self) -> SecretString {
        let pairings: Vec<_> = self.candidates.iter().map(|item| &item.pairing).collect();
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
        let (previous, pairings): (PriorEnrollment, Vec<PairingId>) =
            serde_json::from_str(lines.next()?).ok()?;
        if pairings.is_empty() || pairings.len() > MAX_EARLIER_PROPOSALS + 1 {
            return None;
        }
        let mut candidates = Vec::with_capacity(pairings.len());
        for pairing in pairings {
            let (identity, channel) = lines.next()?.split_once(':')?;
            candidates.push(Candidate {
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

impl MachineIdentity {
    /// Retire proposals only after this computer's confirmed account deletion commits.
    /// An interrupted installation with its new pins still needs the staged keys.
    pub async fn forget_deleted_rejoin(
        &self,
        deleted: &AccountSelection,
    ) -> Result<(), IdentityKeyError> {
        let store = &self.store;
        let _held = store.keys.lock().await;
        if let Some(staged) = store.staged().await?
            && &staged.previous.account == deleted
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
        pairing: Option<&PairingId>,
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
        // Deletion elsewhere or an interrupted cleanup can leave an unused proposal.
        // Require a new, locally retained enrollment of this pair at the pinned issuer.
        if let Some(staged) = &pending
            && staged.previous.machine_id == previous.machine_id
            && staged.previous.addition != previous.addition
            && staged.previous.account.expected_relay_origin
                == previous.account.expected_relay_origin
            && staged.previous.account.expected_user_id != previous.account.expected_user_id
        {
            store.keychain.remove(&store.stage_account()).await?;
            pending = None;
        }
        match (pending, pairing) {
            (Some(staged), _) if staged.previous == previous => Ok(Some(staged.proposal())),
            (_, None) => Ok(None),
            (Some(_), _) => Err(IdentityKeyError::Changed),
            (None, Some(pairing)) => Staged {
                previous,
                candidates: Vec::new(),
            }
            .propose(store, pairing)
            .await
            .map(Some),
        }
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
            || staged.latest().keys() != current.keys
            || staged.previous.machine_id != store.machine_id
            || current.previous.keys != public_keys(&identity, &channel)
        {
            return Err(IdentityKeyError::Changed);
        }
        staged.propose(store, pairing).await
    }

    /// Commit a verified rejoin. Recheck the exact staged pair and old items under
    /// the same lock used for every read and mint. Once queued, follow to completion.
    pub async fn install_rejoin(
        &self,
        rejoin: &Rejoin,
        suffix: &mut TrustedSuffix,
    ) -> Result<(), IdentityKeyError> {
        let store = &self.store;
        let mut cached = store.keys.lock().await;
        let staged = store.staged().await?.ok_or(IdentityKeyError::Lost)?;
        if staged.previous != rejoin.previous
            || staged.latest().keys() != rejoin.keys
            || staged.previous.machine_id != store.machine_id
        {
            return Err(IdentityKeyError::Changed);
        }
        let retained_head = suffix.after.as_ref().ok_or(IdentityKeyError::Changed)?;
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
                _ => None,
            })
            .ok_or(IdentityKeyError::Changed)?;
        let candidate = staged
            .candidates
            .iter()
            .rev()
            .find(|item| item.keys() == verified)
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
        let account = &rejoin.previous.account;
        let mut writes = vec![WriteStatement {
            sql: Cow::Borrowed(
                "UPDATE local_machine SET identity_public_key = @identity,
                     channel_public_key = @channel
                     WHERE machine_id = @machine AND identity_public_key = @oldIdentity
                     AND channel_public_key = @oldChannel
                     AND @head = (SELECT t.statement_hash FROM trust_statements t
                         JOIN hosted_account h ON t.relay_origin = h.relay_origin
                         WHERE h.singleton = 1 AND h.user_id IS NULL AND h.relay_origin = @origin
                         AND t.user_id = @user ORDER BY t.position DESC LIMIT 1)",
            ),
            bindings: StatementBindings::Named(vec![
                text_binding("@machine", store.machine_id.as_str()),
                text_binding("@head", retained_head.as_str()),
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
        }];
        suffix.append_rejoin(&mut writes, account);
        store.writer.write(writes).await?;
        store.install(&mut cached, candidate).await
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
