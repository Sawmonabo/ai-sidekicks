//! Device cards at one already verified statement head. Forget removes a registration
//! row, so the signed history alone identifies a revoked linking device.

use std::collections::BTreeMap;

use crate::trust_statement::{
    DeviceId, IdentityPublicKey, TrustName, TrustSigner, TrustStatement, TrustStatementSignature,
};
use crate::wire::list::BoundedVec;

/// The most recent link under each device id, including revoked keys.
pub type DeviceLinks = BTreeMap<DeviceId, DeviceLink>;

/// Signed facts belonging to one registration.
pub struct DeviceLink {
    /// The identity key at this enrollment.
    pub key: IdentityPublicKey,
    /// The last signed name before revocation or the current head.
    pub name: TrustName,
    /// Who linked this device.
    pub signer: TrustSigner,
    /// The revocation's position in the account chain.
    pub revoked: Option<usize>,
    /// The device signer that was later revoked, named at that revocation.
    pub revoked_linker: Option<TrustName>,
}

struct Enrollment<'a> {
    position: usize,
    key: &'a IdentityPublicKey,
    name: &'a TrustName,
    signer: TrustSigner,
    signers: Vec<usize>,
    revoked: Option<usize>,
}

/// Resolve signatures at link time. A later link can reuse an id with a different key,
/// so keep earlier enrollments until every signer's final name is known.
pub fn device_links<'a>(statements: impl IntoIterator<Item = &'a TrustStatement>) -> DeviceLinks {
    let mut current = BTreeMap::<&DeviceId, Enrollment<'a>>::new();
    let mut revoked = BTreeMap::new();
    for (position, statement) in statements.into_iter().enumerate() {
        match statement {
            TrustStatement::DeviceLinked {
                device_id,
                identity_key,
                name,
                signatures,
                ..
            } => {
                let signers = signatures
                    .as_slice()
                    .iter()
                    .filter_map(|signature| match signature {
                        TrustStatementSignature::Device { device_id, .. } => {
                            current.get(device_id).map(|source| source.position)
                        }
                        TrustStatementSignature::Machine { .. }
                        | TrustStatementSignature::Passkey { .. } => None,
                    })
                    .collect();
                current.insert(
                    device_id,
                    Enrollment {
                        position,
                        key: identity_key,
                        name,
                        signer: signer(signatures),
                        signers,
                        revoked: None,
                    },
                );
            }
            TrustStatement::DeviceRenamed {
                device_id, name, ..
            } => {
                if let Some(link) = current.get_mut(device_id) {
                    link.name = name;
                }
            }
            TrustStatement::DeviceRevoked { device_id, .. } => {
                if let Some(link) = current.get_mut(device_id) {
                    link.revoked = Some(position);
                    revoked.insert(link.position, link.name);
                }
            }
            TrustStatement::AccountPasskeyAdded { .. }
            | TrustStatement::AccountPasskeyRemoved { .. }
            | TrustStatement::MachineAdded { .. }
            | TrustStatement::MachineRenamed { .. }
            | TrustStatement::MachineRemoved { .. } => {}
        }
    }
    current
        .into_iter()
        .map(|(id, entry)| {
            let revoked_linker = entry
                .signers
                .iter()
                .find_map(|position| revoked.get(position).copied())
                .cloned();
            (
                id.clone(),
                DeviceLink {
                    key: entry.key.clone(),
                    name: entry.name.clone(),
                    signer: entry.signer,
                    revoked: entry.revoked,
                    revoked_linker,
                },
            )
        })
        .collect()
}

/// The signer shown on a device or passkey row.
pub fn signer(signatures: &BoundedVec<TrustStatementSignature, 1, { usize::MAX }>) -> TrustSigner {
    match signatures
        .as_slice()
        .first()
        .expect("signed statements require at least one signature")
    {
        TrustStatementSignature::Device { device_id, .. } => TrustSigner::Device {
            device_id: device_id.clone(),
        },
        TrustStatementSignature::Machine { machine_id, .. } => TrustSigner::Machine {
            machine_id: machine_id.clone(),
        },
        TrustStatementSignature::Passkey { passkey_id, .. } => TrustSigner::Passkey {
            passkey_id: passkey_id.clone(),
        },
    }
}
