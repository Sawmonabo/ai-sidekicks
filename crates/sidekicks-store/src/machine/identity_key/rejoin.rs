//! Confirmation can reach the issuer before the claimant receives its reply. Keep one
//! candidate with the machine keys. Only verified account history can authorize its pins.

use std::borrow::Cow;

use ed25519_dalek::SigningKey;
use rusqlite::types::Value;
use secrecy::{ExposeSecret as _, SecretString};
use sidekicks_contracts::trust_statement::{
    ChannelPublicKey, MachineIdentityKey, TrustStatementHash,
};
use x25519_dalek::StaticSecret;

use super::{
    CachedKeys, IdentityKeyError, KeyRole, MachineIdentity, MachineKeyStore, MachinePublicKeys,
    RecordedKeys, Resolved, public_keys,
};
use crate::credential_store::seed_item::{Seed, encode_seed, item_seed, random_seed};
use crate::database::statement::{StatementBindings, WriteStatement, text_binding};
use crate::machine::registry::trust::PriorEnrollment;

/// Only the public halves can leave the store ahead of the sign-in decision.
pub struct Rejoin {
    /// The exact addition that must have been removed.
    pub previous: PriorEnrollment,
    /// The proposed keys, inactive until the signed enrollment is verified.
    pub keys: MachinePublicKeys,
}

struct Staged {
    previous: PriorEnrollment,
    identity: Seed,
    channel: Seed,
}

impl Staged {
    fn keys(&self) -> MachinePublicKeys {
        public_keys(
            &Resolved::of_seed(&self.identity),
            &Resolved::of_seed(&self.channel),
        )
    }

    fn encode(&self) -> SecretString {
        let mut item =
            serde_json::to_string(&self.previous).expect("public enrollment fields serialize");
        let identity = encode_seed(&self.identity);
        let channel = encode_seed(&self.channel);
        item.reserve(identity.expose_secret().len() + channel.expose_secret().len() + 2);
        item.push('|');
        item.push_str(identity.expose_secret());
        item.push(':');
        item.push_str(channel.expose_secret());
        SecretString::from(item)
    }

    fn decode(item: &SecretString) -> Option<Self> {
        let (metadata, seeds) = item.expose_secret().rsplit_once('|')?;
        let (identity, channel) = seeds.split_once(':')?;
        Some(Self {
            previous: serde_json::from_str(metadata).ok()?,
            identity: item_seed(&SecretString::from(identity.to_owned()))?,
            channel: item_seed(&SecretString::from(channel.to_owned()))?,
        })
    }
}

impl MachineIdentity {
    /// Only an explicit link creates a candidate. An ordinary sign-in can recover an
    /// existing one. Refuse an intervening change of either installed key.
    pub async fn rejoin(
        &self,
        previous: Option<PriorEnrollment>,
        create: bool,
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
        let staged = match pending {
            Some(staged) if staged.previous == previous => staged,
            _ if !create => return Ok(None),
            _ => {
                let staged = Staged {
                    previous,
                    identity: random_seed()?,
                    channel: random_seed()?,
                };
                store
                    .keychain
                    .write_verified(&store.stage_account(), &staged.encode())
                    .await?;
                staged
            }
        };
        Ok(Some(Rejoin {
            keys: staged.keys(),
            previous: staged.previous,
        }))
    }

    /// Commit a verified rejoin. Recheck the exact staged pair and old items under
    /// the same lock used for every read and mint. Once queued, follow to completion.
    pub async fn install_rejoin(
        &self,
        rejoin: &Rejoin,
        retained_head: &TrustStatementHash,
    ) -> Result<(), IdentityKeyError> {
        let store = &self.store;
        let mut cached = store.keys.lock().await;
        let staged = store.staged().await?.ok_or(IdentityKeyError::Lost)?;
        if staged.previous != rejoin.previous
            || staged.keys() != rejoin.keys
            || staged.previous.machine_id != store.machine_id
        {
            return Err(IdentityKeyError::Changed);
        }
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
        let (new_identity, new_channel) = halves(&rejoin.keys);
        let account = &rejoin.previous.account;
        store
            .writer
            .write(vec![WriteStatement {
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
            }])
            .await?;
        store.install(&mut cached, &staged).await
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
        let next = staged.keys();
        let (identity, channel) = halves(&next);
        if staged.previous.machine_id != self.machine_id
            || self.read_pin(KeyRole::Identity).await?.as_ref() != Some(identity)
            || self.read_pin(KeyRole::Channel).await?.as_ref() != Some(channel)
        {
            return Ok(false);
        }
        self.install(cached, &staged).await?;
        Ok(true)
    }

    async fn install(
        &self,
        cached: &mut CachedKeys,
        staged: &Staged,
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
