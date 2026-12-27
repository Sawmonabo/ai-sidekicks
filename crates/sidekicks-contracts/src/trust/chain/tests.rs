use std::collections::BTreeSet;

use base64::Engine as _;
use ed25519_dalek::{Signer as _, SigningKey};
use rstest::rstest;
use serde_json::{Value, json};

use super::{ChainBreak, ChainRefusal, EndedKey, SignaturePlace, VerifiedChain, check_chain};
use crate::trust::canonical::{canonical_bytes, statement_hash};
use crate::trust_statement::{MachineIdentityKey, TrustStatement};
use crate::wire::base64::{Base64Array, STANDARD_BASE64};

const PASSKEY_ID: &str = "cGFzc2tleS0x";

/// Who signs a test statement: a machine's key, or the one passkey, whose assertion the test
/// counts as verified by handing its place to the walk.
#[derive(Clone, Copy)]
enum TestSigner<'a> {
    Machine(&'a str, &'a SigningKey),
    Passkey,
}

/// Statements in order, each signed over its canonical bytes.
#[derive(Default)]
struct TestChain {
    statements: Vec<TrustStatement>,
    verified_passkey_signatures: BTreeSet<SignaturePlace>,
}

impl TestChain {
    /// Appends `members` linked to the last statement's hash, or `null` for the first.
    fn push(&mut self, members: Value, signers: &[TestSigner<'_>]) {
        let link = self
            .statements
            .last()
            .map_or(Value::Null, |last| json!(statement_hash(last).as_str()));
        self.push_linked(members, link, signers);
    }

    /// Appends `members` with `previousHash` set to `link`.
    fn push_linked(&mut self, mut members: Value, link: Value, signers: &[TestSigner<'_>]) {
        members["previousHash"] = link;
        members["issuedAt"] = json!("2026-01-01T00:00:00.000Z");
        members["signatures"] =
            json!([{ "signer": "machine", "machineId": "machine-1", "signature": "AAAA" }]);
        let unsigned: TrustStatement =
            serde_json::from_value(members.clone()).expect("the statement reads");
        let bytes = canonical_bytes(&unsigned);
        let position = self.statements.len();
        let mut signatures = Vec::new();
        for (index, signer) in signers.iter().enumerate() {
            signatures.push(match signer {
                TestSigner::Machine(machine_id, key) => json!({
                    "signer": "machine",
                    "machineId": machine_id,
                    "signature": STANDARD_BASE64.encode(key.sign(bytes.as_bytes()).to_bytes()),
                }),
                TestSigner::Passkey => {
                    self.verified_passkey_signatures.insert(SignaturePlace {
                        statement: position,
                        signature: index,
                    });
                    json!({
                        "signer": "passkey",
                        "passkeyId": PASSKEY_ID,
                        "authenticatorData": "AA",
                        "clientDataJson": "AA",
                        "signature": "AA",
                        "challengeNonce": "A".repeat(43),
                    })
                }
            });
        }
        members["signatures"] = Value::Array(signatures);
        self.statements
            .push(serde_json::from_value(members).expect("the signed statement reads"));
    }

    fn check(&self) -> Result<VerifiedChain<'_>, ChainRefusal> {
        check_chain(&self.statements, &self.verified_passkey_signatures)
    }
}

fn machine_added(machine_id: &str, key: &SigningKey, channel_byte: u8) -> Value {
    json!({
        "kind": "machine.added",
        "machineId": machine_id,
        "identityKey": {
            "algorithm": "ed25519",
            "publicKey": STANDARD_BASE64.encode(key.verifying_key().to_bytes()),
        },
        "channelKey": {
            "algorithm": "x25519",
            "publicKey": STANDARD_BASE64.encode([channel_byte; 32]),
        },
        "name": "Studio",
    })
}

fn machine_renamed(machine_id: &str, name: &str) -> Value {
    json!({ "kind": "machine.renamed", "machineId": machine_id, "name": name })
}

/// The opening machine, then the passkey it adds.
fn opened_chain(first: &SigningKey) -> TestChain {
    let mut chain = TestChain::default();
    chain.push(
        machine_added("machine-1", first, 1),
        &[TestSigner::Machine("machine-1", first)],
    );
    chain.push(
        json!({
            "kind": "account.passkey.added",
            "passkeyId": PASSKEY_ID,
            "publicKey": { "coseAlgorithm": -7, "coseKey": "AQID" },
            "platform": "iCloud Keychain",
        }),
        &[TestSigner::Machine("machine-1", first)],
    );
    chain
}

/// The passkey adds `machine-2` under `old_key`, which signs a rename; then a `machine.added` for
/// its live id names `new_key`, signed by `signer`, at position 4.
fn replaced_chain(
    first: &SigningKey,
    old_key: &SigningKey,
    new_key: &SigningKey,
    signer: TestSigner<'_>,
) -> TestChain {
    let mut chain = opened_chain(first);
    chain.push(
        machine_added("machine-2", old_key, 2),
        &[TestSigner::Passkey],
    );
    chain.push(
        machine_renamed("machine-2", "Kitchen"),
        &[TestSigner::Machine("machine-2", old_key)],
    );
    chain.push(machine_added("machine-2", new_key, 3), &[signer]);
    chain
}

fn refusal_at(result: Result<VerifiedChain<'_>, ChainRefusal>, position: usize) -> ChainBreak {
    let refusal = result.expect_err("the chain is refused");
    assert_eq!(refusal.position, position, "refused at {refusal:?}");
    refusal.break_kind
}

/// Mutations: ending a key backward, so what it added before falls; trusting an ended key, under
/// its own id or another; and trusting both keys of one machine id at once.
#[test]
fn a_chain_trusts_what_an_ended_key_added_before_and_refuses_what_it_signs_after() {
    let first = SigningKey::from_bytes(&[1; 32]);
    let old_key = SigningKey::from_bytes(&[2; 32]);
    let new_key = SigningKey::from_bytes(&[3; 32]);

    let mut chain = opened_chain(&first);
    chain.push(
        machine_added("machine-2", &old_key, 2),
        &[TestSigner::Passkey],
    );
    chain.push(
        json!({ "kind": "account.passkey.removed", "passkeyId": PASSKEY_ID }),
        &[TestSigner::Machine("machine-1", &first)],
    );
    let verified = chain.check().expect("the chain verifies");
    assert!(
        verified
            .machines
            .iter()
            .any(|machine| machine.machine_id.as_str() == "machine-2")
    );
    assert!(verified.passkeys.is_empty());
    chain.push(
        machine_renamed("machine-2", "Kitchen"),
        &[TestSigner::Passkey],
    );
    assert!(matches!(refusal_at(chain.check(), 4), ChainBreak::Signer));

    let mut chain = replaced_chain(&first, &old_key, &new_key, TestSigner::Passkey);
    let verified = chain.check().expect("the passkey replaces the live key");
    let machine_two = verified
        .machines
        .iter()
        .find(|machine| machine.machine_id.as_str() == "machine-2")
        .expect("the machine stays trusted");
    let new_identity_key = MachineIdentityKey::Ed25519 {
        public_key: Base64Array::new(new_key.verifying_key().to_bytes()),
    };
    let old_identity_key = MachineIdentityKey::Ed25519 {
        public_key: Base64Array::new(old_key.verifying_key().to_bytes()),
    };
    assert_eq!(machine_two.identity_key, &new_identity_key);
    assert!(
        verified
            .ended_keys
            .iter()
            .any(|ended| matches!(ended, EndedKey::Machine(key) if **key == old_identity_key))
    );
    let latest = verified
        .latest_machine_added
        .iter()
        .find(|(machine_id, _)| machine_id.as_str() == "machine-2")
        .map(|(_, latest)| latest.position);
    assert_eq!(latest, Some(4));
    chain.push(
        machine_renamed("machine-2", "Attic"),
        &[TestSigner::Machine("machine-2", &old_key)],
    );
    assert!(matches!(
        refusal_at(chain.check(), 5),
        ChainBreak::Signature(_)
    ));

    let by_old_key = replaced_chain(
        &first,
        &old_key,
        &new_key,
        TestSigner::Machine("machine-2", &old_key),
    );
    assert!(matches!(
        refusal_at(by_old_key.check(), 4),
        ChainBreak::ReplacementWithoutPasskey
    ));

    // A removed machine's key comes back under another id.
    let mut chain = opened_chain(&first);
    chain.push(
        machine_added("machine-2", &old_key, 2),
        &[TestSigner::Machine("machine-1", &first)],
    );
    chain.push(
        json!({ "kind": "machine.removed", "machineId": "machine-2" }),
        &[TestSigner::Machine("machine-1", &first)],
    );
    chain.push(
        machine_added("machine-3", &old_key, 3),
        &[TestSigner::Machine("machine-1", &first)],
    );
    assert!(matches!(
        refusal_at(chain.check(), 4),
        ChainBreak::KeyReused
    ));
}

/// What breaks the statement in the middle of a chain whose newest statement is sound.
#[derive(Clone, Copy)]
enum ChainFault {
    Link,
    SecondOpening,
    Signature,
}

/// Mutation: checking only the newest statement.
#[rstest]
#[case::broken_link(ChainFault::Link)]
#[case::second_opening(ChainFault::SecondOpening)]
#[case::bad_signature(ChainFault::Signature)]
fn a_broken_link_a_second_opening_or_a_bad_signature_refuses_the_whole_chain(
    #[case] fault: ChainFault,
) {
    let first = SigningKey::from_bytes(&[1; 32]);
    let second = SigningKey::from_bytes(&[2; 32]);
    let forger = SigningKey::from_bytes(&[9; 32]);
    let mut chain = TestChain::default();
    chain.push(
        machine_added("machine-1", &first, 1),
        &[TestSigner::Machine("machine-1", &first)],
    );
    let sound_link = json!(statement_hash(&chain.statements[0]).as_str());
    let (link, signer) = match fault {
        ChainFault::Link => (json!("f".repeat(64)), &first),
        ChainFault::SecondOpening => (Value::Null, &first),
        ChainFault::Signature => (sound_link, &forger),
    };
    chain.push_linked(
        machine_added("machine-2", &second, 2),
        link,
        &[TestSigner::Machine("machine-1", signer)],
    );
    chain.push(
        machine_renamed("machine-1", "Kitchen"),
        &[TestSigner::Machine("machine-1", &first)],
    );
    let refused = refusal_at(chain.check(), 1);
    match fault {
        ChainFault::Link | ChainFault::SecondOpening => {
            assert!(matches!(refused, ChainBreak::Link));
        }
        ChainFault::Signature => assert!(matches!(refused, ChainBreak::Signature(_))),
    }
}
