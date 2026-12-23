//! The ceremony fence: every challenge is chosen here, stored with a five-minute expiry and the
//! transaction id its caller quotes back, and consumed once by a `DELETE … RETURNING`, so two
//! verifies of one challenge never both pass. Every expiry reads the router's one clock.

use jiff::Timestamp;
use serde::Deserialize;
use sidekicks_contracts::account::oauth::{OAuth32ByteValue, OAuthRequestUri};
use sidekicks_contracts::trust::canonical::{bound_challenge, passkey_challenge};
use sidekicks_contracts::trust_statement::{ChallengeNonce, TrustStatementHash};
use sidekicks_contracts::webauthn::ceremony::{WebAuthnChallenge, WebAuthnTransactionId};
use sidekicks_contracts::wire::id::mint_uuid_v7;

use crate::account_store::{AccountStore, AccountStoreError, SqlValue};

/// How long a challenge is good, in seconds.
const CHALLENGE_LIFETIME_SECONDS: i64 = 300;

/// The ceremony a challenge was issued for, as `webauthn_challenges.ceremony` keeps it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ceremony {
    /// Adding a passkey.
    Registration,
    /// Signing in with one.
    Authentication,
}

/// A challenge issued: what its options carry.
#[derive(Clone, Debug)]
pub(crate) struct IssuedChallenge {
    /// The challenge.
    pub(crate) challenge: WebAuthnChallenge,
    /// The transaction the verify quotes.
    pub(crate) transaction_id: WebAuthnTransactionId,
    /// With a statement hash, the nonce the challenge was made from.
    pub(crate) nonce: Option<ChallengeNonce>,
}

#[derive(Deserialize)]
struct StoredChallenge {
    challenge: String,
}

/// Why a challenge could not be issued.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ChallengeError {
    /// The store refused a statement.
    #[error("the challenge store failed")]
    Store(#[from] AccountStoreError),
    /// The system's random source failed.
    #[error("the random source failed")]
    Random(#[source] getrandom::Error),
}

/// A transaction belongs to exactly one page, signed-in user or independent authentication.
#[derive(Clone, Copy)]
pub(crate) enum ChallengeOwner<'a> {
    /// A pushed sign-in, never redeemable at the token-issuing passkey route.
    Page(&'a OAuthRequestUri),
    /// The user adding a passkey.
    User(&'a str),
    /// A standalone sign-in.
    Authentication,
}

/// The input an assertion binds in addition to its random nonce.
pub(crate) enum ChallengeBinding<'a> {
    /// The statement a passkey signs.
    Statement(&'a TrustStatementHash),
    /// The machine's S256 challenge for the first passkey.
    FirstPasskey(&'a OAuth32ByteValue),
}

/// Issues a five-minute challenge. A page keeps only its newest issue of each ceremony.
pub(crate) fn issue_challenge<S: AccountStore>(
    store: &S,
    ceremony: Ceremony,
    owner: ChallengeOwner<'_>,
    binding: Option<ChallengeBinding<'_>>,
    now: Timestamp,
) -> Result<IssuedChallenge, ChallengeError> {
    let random = read_random_bytes()?;
    let nonce = binding
        .as_ref()
        .map(|_| ChallengeNonce::encode(&random).expect("32 bytes are 43 characters"));
    let challenge = match binding {
        None => WebAuthnChallenge::encode(&random).expect("32 bytes are 43 characters"),
        Some(ChallengeBinding::Statement(hash)) => passkey_challenge(&random, hash),
        Some(ChallengeBinding::FirstPasskey(code)) => bound_challenge(&random, &code.decode()),
    };
    let [user, request] = owner.parameters();
    let transaction_id =
        WebAuthnTransactionId::try_from(mint_uuid_v7()).expect("a version 7 UUID is a UUID id");

    store.execute(
        "DELETE FROM webauthn_challenges WHERE expires_at <= ?1",
        &[SqlValue::Integer(now.as_second())],
    )?;
    store.execute(
        "INSERT INTO webauthn_challenges (challenge, transaction_id, user_id, ceremony, \
         expires_at, created_at, request_uri) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
         ON CONFLICT(request_uri, ceremony) DO UPDATE SET challenge = excluded.challenge, \
         transaction_id = excluded.transaction_id, expires_at = excluded.expires_at, \
         created_at = excluded.created_at",
        &[
            SqlValue::Text(challenge.as_str().to_owned()),
            SqlValue::Text(transaction_id.text().as_str().to_owned()),
            user,
            SqlValue::Text(ceremony.as_str().to_owned()),
            SqlValue::Integer(now.as_second() + CHALLENGE_LIFETIME_SECONDS),
            SqlValue::Integer(now.as_second()),
            request,
        ],
    )?;
    Ok(IssuedChallenge {
        challenge,
        transaction_id,
        nonce,
    })
}

/// Reads, without consuming, the live challenge of `transaction_id` for `ceremony` and `owner`.
pub(crate) fn read_challenge<S: AccountStore>(
    store: &S,
    transaction_id: &WebAuthnTransactionId,
    ceremony: Ceremony,
    owner: ChallengeOwner<'_>,
    now: Timestamp,
) -> Result<Option<String>, AccountStoreError> {
    Ok(store
        .query::<StoredChallenge>(
            "SELECT challenge FROM webauthn_challenges WHERE transaction_id = ?1 \
             AND ceremony = ?2 AND user_id IS ?3 AND request_uri IS ?4 AND expires_at > ?5",
            &challenge_key(transaction_id, ceremony, owner, now),
        )?
        .pop()
        .map(|row| row.challenge))
}

/// Consumes `challenge` inside the caller's step when it is still the live challenge of
/// `transaction_id` for `ceremony` and `owner` at `now`, returning whether it matched.
pub(crate) fn consume_challenge<S: AccountStore>(
    store: &S,
    challenge: &str,
    transaction_id: &WebAuthnTransactionId,
    ceremony: Ceremony,
    owner: ChallengeOwner<'_>,
    now: Timestamp,
) -> Result<bool, AccountStoreError> {
    let mut parameters = challenge_key(transaction_id, ceremony, owner, now).to_vec();
    parameters.push(SqlValue::Text(challenge.to_owned()));
    let consumed: Vec<StoredChallenge> = store.query(
        "DELETE FROM webauthn_challenges WHERE transaction_id = ?1 AND ceremony = ?2 \
         AND user_id IS ?3 AND request_uri IS ?4 AND expires_at > ?5 \
         AND challenge = ?6 RETURNING challenge",
        &parameters,
    )?;
    Ok(!consumed.is_empty())
}

impl Ceremony {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Registration => "registration",
            Self::Authentication => "authentication",
        }
    }
}

fn challenge_key(
    transaction_id: &WebAuthnTransactionId,
    ceremony: Ceremony,
    owner: ChallengeOwner<'_>,
    now: Timestamp,
) -> [SqlValue; 5] {
    let [user, request] = owner.parameters();
    [
        SqlValue::Text(transaction_id.text().as_str().to_owned()),
        SqlValue::Text(ceremony.as_str().to_owned()),
        user,
        request,
        SqlValue::Integer(now.as_second()),
    ]
}

impl ChallengeOwner<'_> {
    fn parameters(self) -> [SqlValue; 2] {
        match self {
            Self::Page(uri) => [SqlValue::Null, SqlValue::Text(uri.as_str().to_owned())],
            Self::User(user) => [SqlValue::Text(user.to_owned()), SqlValue::Null],
            Self::Authentication => [SqlValue::Null, SqlValue::Null],
        }
    }
}

/// Draws a fresh challenge, nonce, code or user handle from the system random source.
pub(crate) fn read_random_bytes() -> Result<[u8; 32], ChallengeError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(ChallengeError::Random)?;
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use jiff::Timestamp;

    use super::{Ceremony, ChallengeOwner, consume_challenge, issue_challenge, read_challenge};
    use crate::account_store::{AccountStore, open_account_file};

    fn at(second: i64) -> Timestamp {
        Timestamp::from_second(second).unwrap()
    }

    #[test]
    fn a_challenge_is_consumed_once_inside_its_life_by_its_own_transaction_ceremony_and_user() {
        let folder = tempfile::tempdir().unwrap();
        let store = open_account_file(&folder.path().join("account.sqlite")).unwrap();
        let issue = |ceremony| {
            store
                .write_step(|step| {
                    issue_challenge(
                        step,
                        ceremony,
                        ChallengeOwner::Authentication,
                        None,
                        at(1_000),
                    )
                })
                .unwrap()
        };
        let consume = |issued: &super::IssuedChallenge, ceremony, now| {
            store
                .write_step(|step| {
                    consume_challenge(
                        step,
                        issued.challenge.as_str(),
                        &issued.transaction_id,
                        ceremony,
                        ChallengeOwner::Authentication,
                        at(now),
                    )
                })
                .unwrap()
        };

        let first = issue(Ceremony::Authentication);
        let other = issue(Ceremony::Authentication);
        let mistaken = super::IssuedChallenge {
            transaction_id: other.transaction_id,
            ..first.clone()
        };
        assert!(
            !consume(&mistaken, Ceremony::Authentication, 1_000),
            "another transaction"
        );
        assert!(
            !consume(&first, Ceremony::Registration, 1_000),
            "an authentication challenge on the registration leg"
        );
        assert!(
            !consume(&first, Ceremony::Authentication, 1_300),
            "at its expiry"
        );
        assert_eq!(
            store
                .write_step(|step| read_challenge(
                    step,
                    &first.transaction_id,
                    Ceremony::Authentication,
                    ChallengeOwner::Authentication,
                    at(1_299)
                ))
                .unwrap()
                .as_deref(),
            Some(first.challenge.as_str())
        );
        assert!(
            consume(&first, Ceremony::Authentication, 1_299),
            "a second before"
        );
        assert!(
            !consume(&first, Ceremony::Authentication, 1_299),
            "a second consume"
        );

        let registration = issue(Ceremony::Registration);
        assert!(
            !consume(&registration, Ceremony::Authentication, 1_000),
            "a registration challenge on the authentication leg"
        );

        store
            .run_script(
                "INSERT INTO users (id, display_name, identity_ref) VALUES \
                 ('first', 'Sam', 'one'), ('second', 'Kim', 'two')",
            )
            .unwrap();
        let issued = store
            .write_step(|step| {
                issue_challenge(
                    step,
                    Ceremony::Registration,
                    ChallengeOwner::User("first"),
                    None,
                    at(1_000),
                )
            })
            .unwrap();
        let is_consumed_by = |user_id| {
            store
                .write_step(|step| {
                    consume_challenge(
                        step,
                        issued.challenge.as_str(),
                        &issued.transaction_id,
                        Ceremony::Registration,
                        ChallengeOwner::User(user_id),
                        at(1_000),
                    )
                })
                .unwrap()
        };
        assert!(!is_consumed_by("second"), "another user's challenge");
        assert!(is_consumed_by("first"));
    }
}
