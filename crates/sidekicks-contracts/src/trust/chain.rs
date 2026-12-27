//! The one check of the account's statement chain, in two passes so it stays synchronous: the
//! first lists the passkey checks the caller runs through its own engine, the second walks the
//! chain with the set of passkey signatures that verified and answers the keys trusted at its head,
//! or refuses the whole chain at its first bad statement.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::canonical_json::CanonicalBytes;
use crate::machine::id::MachineId;
use crate::trust::canonical::{canonical_bytes, hash_canonical_bytes, statement_hash};
use crate::trust::passkey::{AuthenticationCheck, build_statement_check};
use crate::trust::signature::{SignatureRefusal, StatementSignerKey, verify_statement_signature};
use crate::trust_statement::{
    ChannelPublicKey, DeviceId, IdentityPublicKey, MachineIdentityKey, PasskeyId, PasskeyPublicKey,
    PlatformDescription, TrustName, TrustStatement, TrustStatementHash, TrustStatementSignature,
};
use crate::wire::instant::WireInstant;

#[cfg(test)]
mod tests;

/// Where one signature sits in a chain: its statement's position and its place in that
/// statement's `signatures`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct SignaturePlace {
    /// The statement's position in the chain, from 0.
    pub statement: usize,
    /// The signature's place in the statement's `signatures`, from 0.
    pub signature: usize,
}

/// One passkey signature's check, for the caller's passkey engine to run.
#[derive(Debug)]
pub struct PasskeySignatureCheck<'a> {
    /// The signature the check is for, which the caller hands back when it verifies.
    pub place: SignaturePlace,
    /// `verifyAuthenticationResponse`'s options for the signature.
    pub check: AuthenticationCheck<'a>,
}

/// Why a chain was refused, with the position of the first bad statement. It names no key bytes.
#[derive(Debug, thiserror::Error)]
#[error("the statement at position {position} breaks the chain: {break_kind}")]
pub struct ChainRefusal {
    /// The first bad statement's position in the chain, from 0.
    pub position: usize,
    /// What the statement breaks.
    #[source]
    pub break_kind: ChainBreak,
}

/// What a refused statement breaks.
#[derive(Debug, thiserror::Error)]
pub enum ChainBreak {
    /// The chain holds no statement; its refusal names position 0.
    #[error("the chain is empty")]
    Empty,
    /// The first statement is no `machine.added` with a `null` link signed by the key it adds.
    #[error("the chain does not open with a machine adding itself")]
    Opening,
    /// A later statement has a `null` link, or names another hash than its predecessor's.
    #[error("the statement does not name its predecessor's hash")]
    Link,
    /// A signature's signer is not trusted at this point, or a passkey's signature did not verify.
    #[error("a signature's signer is not trusted at this point")]
    Signer,
    /// A device's or a machine's signature does not verify under the key its id is trusted with
    /// now; a replaced machine's old key is refused here, since its id names the new key.
    #[error("a signature does not verify")]
    Signature(#[source] SignatureRefusal),
    /// The statement ends, renames or replaces a key the chain does not trust at this point.
    #[error("the statement names a key the chain does not trust")]
    NotTrusted,
    /// The statement adds a device or passkey under an id that is live, or a key the chain has
    /// trusted before under any id or kind.
    #[error("the statement adds a key or an id that is trusted already or was ended")]
    KeyReused,
    /// A `machine.added` for a machine whose key is still trusted is signed by anything but the
    /// account's passkeys.
    #[error("a trusted machine's key is replaced without a passkey")]
    ReplacementWithoutPasskey,
}

/// A machine the chain trusts at its head.
#[derive(Clone, Copy, Debug)]
pub struct TrustedMachine<'a> {
    /// The machine.
    pub machine_id: &'a MachineId,
    /// Its identity key.
    pub identity_key: &'a MachineIdentityKey,
    /// Its channel key.
    pub channel_key: &'a ChannelPublicKey,
    /// Its one name.
    pub name: &'a TrustName,
}

/// A device the chain trusts at its head.
#[derive(Clone, Copy, Debug)]
pub struct TrustedDevice<'a> {
    /// Position of the link that admitted this key, unchanged by a rename.
    pub position: usize,
    /// The device.
    pub device_id: &'a DeviceId,
    /// Its identity key.
    pub identity_key: &'a IdentityPublicKey,
    /// Its channel key.
    pub channel_key: &'a ChannelPublicKey,
    /// Its one name.
    pub name: &'a TrustName,
    /// Its platform.
    pub platform: &'a PlatformDescription,
}

/// A device whose latest link ended. It remains visible but grants no access.
#[derive(Clone, Copy, Debug)]
pub struct RevokedDevice<'a> {
    /// The device at the time of the revocation.
    pub device: TrustedDevice<'a>,
    /// Position of the statement that withdrew the link.
    pub position: usize,
    /// Time signed into the revocation.
    pub revoked_at: &'a WireInstant,
}

/// A passkey the chain trusts at its head.
#[derive(Clone, Copy, Debug)]
pub struct TrustedPasskey<'a> {
    /// The exact addition still active for this id.
    pub position: usize,
    /// When the addition was signed.
    pub added_at: &'a WireInstant,
    /// Name of a device that signed the addition and whose key was later revoked.
    pub revoked_device: Option<&'a TrustName>,
    /// The passkey's credential id.
    pub passkey_id: &'a PasskeyId,
    /// Its COSE public key.
    pub public_key: &'a PasskeyPublicKey,
    /// The platform that holds it.
    pub platform: &'a PlatformDescription,
}

/// A key the chain ended, which it never trusts again.
#[derive(Clone, Copy, Debug)]
pub enum EndedKey<'a> {
    /// A machine's identity key.
    Machine(&'a MachineIdentityKey),
    /// A device's identity key.
    Device(&'a IdentityPublicKey),
    /// A passkey's key.
    Passkey(&'a PasskeyPublicKey),
}

/// The latest `machine.added` for one machine id, which a key change at sign-in is read against.
#[derive(Clone, Copy, Debug)]
pub struct LatestMachineAdded<'a> {
    /// A passkey replaced a key that was still active on this same computer.
    pub replaced_active: bool,
    /// The statement's position in the chain.
    pub position: usize,
    /// The statement.
    pub statement: &'a TrustStatement,
}

/// What a chain that verified trusts at its head, borrowed from its statements; each list is
/// sorted by id.
#[derive(Debug)]
pub struct VerifiedChain<'a> {
    /// The hash of the chain's newest statement.
    pub head_hash: TrustStatementHash,
    /// The machines trusted at the head.
    pub machines: Vec<TrustedMachine<'a>>,
    /// The devices trusted at the head.
    pub devices: Vec<TrustedDevice<'a>>,
    /// The devices whose latest links were revoked, for display only.
    pub revoked_devices: Vec<RevokedDevice<'a>>,
    /// The passkeys trusted at the head.
    pub passkeys: Vec<TrustedPasskey<'a>>,
    /// Every key the chain ended, in chain order.
    pub ended_keys: Vec<EndedKey<'a>>,
    /// The latest `machine.added` for each machine id the chain names.
    pub latest_machine_added: HashMap<&'a MachineId, LatestMachineAdded<'a>>,
}

/// The first pass: the check of every passkey signature in `statements` whose passkey the chain
/// has added and not removed before that statement, under the key its `account.passkey.added`
/// gave it, for `relying_party_id` and `origins`. A signature by any other passkey gets no check,
/// so the walk refuses it in chain order.
pub fn passkey_checks<'a>(
    statements: &'a [TrustStatement],
    relying_party_id: &'a str,
    origins: &'a [String],
) -> Vec<PasskeySignatureCheck<'a>> {
    let mut live_passkeys: HashMap<&'a PasskeyId, &'a PasskeyPublicKey> = HashMap::new();
    let mut checks = Vec::new();
    for (position, statement) in statements.iter().enumerate() {
        // Hashed only when the statement carries a passkey signature to check.
        let mut hash = None;
        for (index, signature) in statement_signatures(statement).iter().enumerate() {
            let TrustStatementSignature::Passkey { passkey_id, .. } = signature else {
                continue;
            };
            let Some(passkey) = live_passkeys.get(passkey_id).copied() else {
                continue;
            };
            let hash = hash.get_or_insert_with(|| statement_hash(statement));
            let check = build_statement_check(signature, hash, passkey, relying_party_id, origins)
                .expect("a passkey signature builds a passkey check");
            checks.push(PasskeySignatureCheck {
                place: SignaturePlace {
                    statement: position,
                    signature: index,
                },
                check,
            });
        }
        match statement {
            TrustStatement::AccountPasskeyAdded {
                passkey_id,
                public_key,
                ..
            } => {
                live_passkeys.insert(passkey_id, public_key);
            }
            TrustStatement::AccountPasskeyRemoved { passkey_id, .. } => {
                live_passkeys.remove(passkey_id);
            }
            TrustStatement::DeviceLinked { .. }
            | TrustStatement::DeviceRenamed { .. }
            | TrustStatement::DeviceRevoked { .. }
            | TrustStatement::MachineAdded { .. }
            | TrustStatement::MachineRenamed { .. }
            | TrustStatement::MachineRemoved { .. } => {}
        }
    }
    checks
}

/// The second pass: walks `statements` in one pass, trusting a passkey signature only when its
/// place is in `verified_passkey_signatures`, the first pass's checks that verified. Fails with
/// [`ChainRefusal`] naming the first statement that breaks a link, a signature or a signer's
/// trust; a refusal refuses the whole chain.
pub fn check_chain<'a>(
    statements: &'a [TrustStatement],
    verified_passkey_signatures: &BTreeSet<SignaturePlace>,
) -> Result<VerifiedChain<'a>, ChainRefusal> {
    let mut walk = ChainWalk::default();
    let mut previous_hash: Option<TrustStatementHash> = None;
    for (position, statement) in statements.iter().enumerate() {
        let refuse = |break_kind| ChainRefusal {
            position,
            break_kind,
        };
        let bytes = canonical_bytes(statement);
        match (&previous_hash, statement_link(statement)) {
            (None, None) => walk.open(statement, &bytes).map_err(refuse)?,
            (Some(expected), Some(named)) if expected == named => {
                let is_by_passkey_only = walk
                    .verify_signers(statement, &bytes, |signature| {
                        verified_passkey_signatures.contains(&SignaturePlace {
                            statement: position,
                            signature,
                        })
                    })
                    .map_err(refuse)?;
                walk.apply(position, statement, is_by_passkey_only)
                    .map_err(refuse)?;
            }
            (None, Some(_)) => return Err(refuse(ChainBreak::Opening)),
            (Some(_), None | Some(_)) => return Err(refuse(ChainBreak::Link)),
        }
        previous_hash = Some(hash_canonical_bytes(&bytes));
    }
    let head_hash = previous_hash.ok_or(ChainRefusal {
        position: 0,
        break_kind: ChainBreak::Empty,
    })?;
    Ok(walk.into_verified(head_hash))
}

// A machine id's entry: its latest key and whether that key is still trusted.
struct MachineEntry<'a> {
    identity_key: &'a MachineIdentityKey,
    channel_key: &'a ChannelPublicKey,
    name: &'a TrustName,
    is_trusted: bool,
}

// A device id's entry.
struct DeviceEntry<'a> {
    device: TrustedDevice<'a>,
    revoked: Option<(usize, &'a WireInstant)>,
}

// A passkey id's entry.
struct PasskeyEntry<'a> {
    position: usize,
    added_at: &'a WireInstant,
    device_signers: Vec<&'a [u8]>,
    public_key: &'a PasskeyPublicKey,
    platform: &'a PlatformDescription,
    is_trusted: bool,
}

// What the walk has read so far: every id the chain named, with whether its key is trusted now,
// and the bytes of every key it has ever trusted, live or ended, under any id or kind.
#[derive(Default)]
struct ChainWalk<'a> {
    machines: HashMap<&'a MachineId, MachineEntry<'a>>,
    devices: HashMap<&'a DeviceId, DeviceEntry<'a>>,
    revoked_devices: HashMap<&'a [u8], &'a TrustName>,
    passkeys: HashMap<&'a PasskeyId, PasskeyEntry<'a>>,
    added_key_bytes: HashSet<&'a [u8]>,
    ended_keys: Vec<EndedKey<'a>>,
    latest_machine_added: HashMap<&'a MachineId, LatestMachineAdded<'a>>,
}

impl<'a> ChainWalk<'a> {
    // Reads the opening statement: a `machine.added` signed only by the key it adds.
    fn open(
        &mut self,
        statement: &'a TrustStatement,
        bytes: &CanonicalBytes,
    ) -> Result<(), ChainBreak> {
        let TrustStatement::MachineAdded {
            signatures,
            machine_id,
            identity_key,
            channel_key,
            name,
            ..
        } = statement
        else {
            return Err(ChainBreak::Opening);
        };
        for signature in signatures.as_slice() {
            let TrustStatementSignature::Machine {
                machine_id: signer, ..
            } = signature
            else {
                return Err(ChainBreak::Opening);
            };
            if signer != machine_id {
                return Err(ChainBreak::Opening);
            }
            verify_statement_signature(
                bytes.as_bytes(),
                signature,
                StatementSignerKey::Machine(identity_key),
            )
            .map_err(ChainBreak::Signature)?;
        }
        self.add_key_bytes(machine_key_bytes(identity_key))?;
        self.add_key_bytes(channel_key_bytes(channel_key))?;
        self.machines.insert(
            machine_id,
            MachineEntry {
                identity_key,
                channel_key,
                name,
                is_trusted: true,
            },
        );
        self.latest_machine_added.insert(
            machine_id,
            LatestMachineAdded {
                replaced_active: false,
                position: 0,
                statement,
            },
        );
        Ok(())
    }

    // Checks every signature of a later statement against a key trusted at this point, and
    // answers whether every signature is a passkey's.
    fn verify_signers(
        &self,
        statement: &'a TrustStatement,
        bytes: &CanonicalBytes,
        is_passkey_verified: impl Fn(usize) -> bool,
    ) -> Result<bool, ChainBreak> {
        let mut is_by_passkey_only = true;
        for (index, signature) in statement_signatures(statement).iter().enumerate() {
            match signature {
                TrustStatementSignature::Machine { machine_id, .. } => {
                    is_by_passkey_only = false;
                    let entry = self
                        .machines
                        .get(machine_id)
                        .filter(|entry| entry.is_trusted)
                        .ok_or(ChainBreak::Signer)?;
                    verify_statement_signature(
                        bytes.as_bytes(),
                        signature,
                        StatementSignerKey::Machine(entry.identity_key),
                    )
                    .map_err(ChainBreak::Signature)?;
                }
                TrustStatementSignature::Device { device_id, .. } => {
                    is_by_passkey_only = false;
                    let entry = self
                        .devices
                        .get(device_id)
                        .filter(|entry| entry.revoked.is_none())
                        .ok_or(ChainBreak::Signer)?;
                    verify_statement_signature(
                        bytes.as_bytes(),
                        signature,
                        StatementSignerKey::Device(entry.device.identity_key),
                    )
                    .map_err(ChainBreak::Signature)?;
                }
                TrustStatementSignature::Passkey { passkey_id, .. } => {
                    let is_trusted = self
                        .passkeys
                        .get(passkey_id)
                        .is_some_and(|entry| entry.is_trusted);
                    if !is_trusted || !is_passkey_verified(index) {
                        return Err(ChainBreak::Signer);
                    }
                }
            }
        }
        Ok(is_by_passkey_only)
    }

    // Applies a later statement whose signers verified: it trusts, ends or renames one key.
    fn apply(
        &mut self,
        position: usize,
        statement: &'a TrustStatement,
        is_by_passkey_only: bool,
    ) -> Result<(), ChainBreak> {
        match statement {
            TrustStatement::MachineAdded {
                machine_id,
                identity_key,
                channel_key,
                name,
                ..
            } => {
                let prior = self
                    .machines
                    .get(machine_id)
                    .filter(|entry| entry.is_trusted);
                let replaced_active = prior.is_some();
                if let Some(entry) = prior {
                    if !is_by_passkey_only {
                        return Err(ChainBreak::ReplacementWithoutPasskey);
                    }
                    self.ended_keys.push(EndedKey::Machine(entry.identity_key));
                }
                self.add_key_bytes(machine_key_bytes(identity_key))?;
                self.add_key_bytes(channel_key_bytes(channel_key))?;
                self.machines.insert(
                    machine_id,
                    MachineEntry {
                        identity_key,
                        channel_key,
                        name,
                        is_trusted: true,
                    },
                );
                self.latest_machine_added.insert(
                    machine_id,
                    LatestMachineAdded {
                        replaced_active,
                        position,
                        statement,
                    },
                );
            }
            TrustStatement::MachineRenamed {
                machine_id, name, ..
            } => {
                let entry = self
                    .machines
                    .get_mut(machine_id)
                    .filter(|entry| entry.is_trusted)
                    .ok_or(ChainBreak::NotTrusted)?;
                entry.name = name;
            }
            TrustStatement::MachineRemoved { machine_id, .. } => {
                let entry = self
                    .machines
                    .get_mut(machine_id)
                    .filter(|entry| entry.is_trusted)
                    .ok_or(ChainBreak::NotTrusted)?;
                entry.is_trusted = false;
                self.ended_keys.push(EndedKey::Machine(entry.identity_key));
            }
            TrustStatement::DeviceLinked {
                device_id,
                identity_key,
                channel_key,
                name,
                platform,
                ..
            } => {
                let is_live = self
                    .devices
                    .get(device_id)
                    .is_some_and(|entry| entry.revoked.is_none());
                if is_live {
                    return Err(ChainBreak::KeyReused);
                }
                self.add_key_bytes(device_key_bytes(identity_key))?;
                self.add_key_bytes(channel_key_bytes(channel_key))?;
                self.devices.insert(
                    device_id,
                    DeviceEntry {
                        device: TrustedDevice {
                            position,
                            device_id,
                            identity_key,
                            channel_key,
                            name,
                            platform,
                        },
                        revoked: None,
                    },
                );
            }
            TrustStatement::DeviceRenamed {
                device_id, name, ..
            } => {
                let entry = self
                    .devices
                    .get_mut(device_id)
                    .filter(|entry| entry.revoked.is_none())
                    .ok_or(ChainBreak::NotTrusted)?;
                entry.device.name = name;
            }
            TrustStatement::DeviceRevoked {
                device_id,
                issued_at,
                ..
            } => {
                let entry = self
                    .devices
                    .get_mut(device_id)
                    .filter(|entry| entry.revoked.is_none())
                    .ok_or(ChainBreak::NotTrusted)?;
                entry.revoked = Some((position, issued_at));
                self.ended_keys
                    .push(EndedKey::Device(entry.device.identity_key));
                self.revoked_devices.insert(
                    device_key_bytes(entry.device.identity_key),
                    entry.device.name,
                );
            }
            TrustStatement::AccountPasskeyAdded {
                passkey_id,
                public_key,
                platform,
                issued_at,
                signatures,
                ..
            } => {
                let is_live = self
                    .passkeys
                    .get(passkey_id)
                    .is_some_and(|entry| entry.is_trusted);
                if is_live {
                    return Err(ChainBreak::KeyReused);
                }
                self.add_key_bytes(public_key.cose_key.as_str().as_bytes())?;
                // Keep the actual signing key. A later link under the same id cannot
                // remove the warning or give it a different device's name.
                let device_signers = signatures
                    .as_slice()
                    .iter()
                    .filter_map(|signature| {
                        let TrustStatementSignature::Device { device_id, .. } = signature else {
                            return None;
                        };
                        self.devices
                            .get(device_id)
                            .map(|entry| device_key_bytes(entry.device.identity_key))
                    })
                    .collect();
                self.passkeys.insert(
                    passkey_id,
                    PasskeyEntry {
                        position,
                        added_at: issued_at,
                        device_signers,
                        public_key,
                        platform,
                        is_trusted: true,
                    },
                );
            }
            TrustStatement::AccountPasskeyRemoved { passkey_id, .. } => {
                let entry = self
                    .passkeys
                    .get_mut(passkey_id)
                    .filter(|entry| entry.is_trusted)
                    .ok_or(ChainBreak::NotTrusted)?;
                entry.is_trusted = false;
                self.ended_keys.push(EndedKey::Passkey(entry.public_key));
            }
        }
        Ok(())
    }

    // Records a key the chain now trusts, refusing one it trusted before under any id or kind,
    // live or ended, so an ended key never comes back and one key never holds two ids.
    fn add_key_bytes(&mut self, key_bytes: &'a [u8]) -> Result<(), ChainBreak> {
        if self.added_key_bytes.insert(key_bytes) {
            Ok(())
        } else {
            Err(ChainBreak::KeyReused)
        }
    }

    fn into_verified(self, head_hash: TrustStatementHash) -> VerifiedChain<'a> {
        let mut machines: Vec<TrustedMachine<'a>> = self
            .machines
            .into_iter()
            .filter(|(_, entry)| entry.is_trusted)
            .map(|(machine_id, entry)| TrustedMachine {
                machine_id,
                identity_key: entry.identity_key,
                channel_key: entry.channel_key,
                name: entry.name,
            })
            .collect();
        machines.sort_by(|left, right| left.machine_id.cmp(right.machine_id));
        let mut devices = Vec::new();
        let mut revoked_devices = Vec::new();
        for DeviceEntry { device, revoked } in self.devices.into_values() {
            if let Some((position, revoked_at)) = revoked {
                revoked_devices.push(RevokedDevice {
                    device,
                    position,
                    revoked_at,
                });
            } else {
                devices.push(device);
            }
        }
        devices.sort_by_key(|device| device.device_id);
        revoked_devices.sort_by_key(|entry| entry.device.device_id);
        let mut passkeys: Vec<TrustedPasskey<'a>> = self
            .passkeys
            .into_iter()
            .filter(|(_, entry)| entry.is_trusted)
            .map(|(passkey_id, entry)| TrustedPasskey {
                position: entry.position,
                added_at: entry.added_at,
                revoked_device: entry
                    .device_signers
                    .iter()
                    .find_map(|key| self.revoked_devices.get(*key).copied()),
                passkey_id,
                public_key: entry.public_key,
                platform: entry.platform,
            })
            .collect();
        passkeys.sort_by(|left, right| left.passkey_id.as_str().cmp(right.passkey_id.as_str()));
        VerifiedChain {
            head_hash,
            machines,
            devices,
            revoked_devices,
            passkeys,
            ended_keys: self.ended_keys,
            latest_machine_added: self.latest_machine_added,
        }
    }
}

/// The exact machine identity bytes used by chain comparisons.
pub(crate) fn machine_key_bytes(key: &MachineIdentityKey) -> &[u8] {
    match key {
        MachineIdentityKey::Ed25519 { public_key } => public_key.as_bytes(),
    }
}

fn channel_key_bytes(key: &ChannelPublicKey) -> &[u8] {
    match key {
        ChannelPublicKey::X25519 { public_key } => public_key.as_bytes(),
    }
}

/// The exact device identity bytes used by chain comparisons.
pub(crate) fn device_key_bytes(key: &IdentityPublicKey) -> &[u8] {
    match key {
        IdentityPublicKey::P256 { public_key } => public_key.as_bytes(),
        IdentityPublicKey::Ed25519 { public_key } => public_key.as_bytes(),
    }
}

/// A statement's signatures in the order supplied, regardless of its kind.
pub fn statement_signatures(statement: &TrustStatement) -> &[TrustStatementSignature] {
    match statement {
        TrustStatement::DeviceLinked { signatures, .. }
        | TrustStatement::DeviceRenamed { signatures, .. }
        | TrustStatement::DeviceRevoked { signatures, .. }
        | TrustStatement::AccountPasskeyAdded { signatures, .. }
        | TrustStatement::AccountPasskeyRemoved { signatures, .. }
        | TrustStatement::MachineAdded { signatures, .. }
        | TrustStatement::MachineRenamed { signatures, .. }
        | TrustStatement::MachineRemoved { signatures, .. } => signatures.as_slice(),
    }
}

// The hash a statement names as its predecessor's; `None` for the opening `null`.
fn statement_link(statement: &TrustStatement) -> Option<&TrustStatementHash> {
    match statement {
        TrustStatement::MachineAdded { previous_hash, .. } => previous_hash.as_ref(),
        TrustStatement::DeviceLinked { previous_hash, .. }
        | TrustStatement::DeviceRenamed { previous_hash, .. }
        | TrustStatement::DeviceRevoked { previous_hash, .. }
        | TrustStatement::AccountPasskeyAdded { previous_hash, .. }
        | TrustStatement::AccountPasskeyRemoved { previous_hash, .. }
        | TrustStatement::MachineRenamed { previous_hash, .. }
        | TrustStatement::MachineRemoved { previous_hash, .. } => Some(previous_hash),
    }
}
