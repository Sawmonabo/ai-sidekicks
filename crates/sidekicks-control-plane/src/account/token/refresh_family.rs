//! A refresh-token family's life: the trade that rotates its token (RFC 6749 §6), the 30-second
//! overlap that answers a late duplicate of the last trade, the end of a family unused for 90 days
//! (RFC 9700 §4.14.2), and the revoke every path that ends a family shares.

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use sidekicks_contracts::account::oauth::OAuthErrorDescription;
use sidekicks_contracts::account::sign_in::UNUSED_SIGN_IN_DAYS;
use sidekicks_contracts::wire::id::mint_uuid_v7;

use crate::account::token::issuer::{
    RefreshClaims, TokenIssueError, TokenKeys, TokenPair, mint_into_family,
};
use crate::account::user_record::read_user;
use crate::account_store::{AccountStore, AccountStoreError, SqlValue};

/// How long a family may go untraded before its next presentation ends it.
const UNUSED_FAMILY_LIMIT: SignedDuration = SignedDuration::from_hours(UNUSED_SIGN_IN_DAYS * 24);

/// How long after a trade the token it replaced still answers, with a copy of the current one.
const ROTATION_OVERLAP: SignedDuration = SignedDuration::from_secs(30);

/// Why a family was revoked, as its `revoked_token_families` and `revoked_jtis` rows keep it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum FamilyRevokeReason {
    /// The person signed out.
    SignOut,
    /// A spent refresh token was presented again.
    RefreshReuse,
    /// An authorization code was presented again.
    CodeReuse,
    /// A device or machine was removed from the account.
    DeviceRevoked,
    /// A passkey approved replacing this machine's old key.
    MachineKeyChanged,
    /// The family went unused past its limit.
    UnusedExpiry,
}

impl FamilyRevokeReason {
    /// The reason as the reason columns hold it.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::SignOut => "signOut",
            Self::RefreshReuse => "refreshReuse",
            Self::CodeReuse => "codeReuse",
            Self::DeviceRevoked => "deviceRevoked",
            Self::MachineKeyChanged => "machineKeyChanged",
            Self::UnusedExpiry => "unusedExpiry",
        }
    }
}

/// What a trade answered.
#[derive(Debug)]
pub(crate) enum RefreshTrade {
    /// A new pair of the family.
    Traded(TokenPair),
    /// `invalid_grant`, naming its cause where one is known, with the family the trade ended.
    Refused {
        /// The cause the reply names.
        description: Option<OAuthErrorDescription>,
        /// The family this presentation revoked, if it ended one.
        ended_family_id: Option<String>,
    },
}

#[derive(Deserialize)]
struct RevokedFamily {
    reason: FamilyRevokeReason,
}

#[derive(Deserialize)]
struct LiveFamily {
    current_jti: String,
    previous_jti: Option<String>,
    issued_at: i64,
    rotated_at: Option<i64>,
    last_traded_at: Option<i64>,
}

/// Trades the opened refresh token `presented` at `now` inside the caller's step: every read and
/// the write that depends on it run here, with the new pair minted inside.
pub(crate) fn trade_refresh_token<S: AccountStore>(
    store: &S,
    keys: &TokenKeys,
    presented: &RefreshClaims,
    now: Timestamp,
) -> Result<RefreshTrade, TokenIssueError> {
    let family_id = SqlValue::Text(presented.family_id.clone());
    let revoked: Vec<RevokedFamily> = store.query(
        "SELECT reason FROM revoked_token_families WHERE family_id = ?1",
        std::slice::from_ref(&family_id),
    )?;
    if let Some(revoked) = revoked.first() {
        return Ok(RefreshTrade::Refused {
            description: describe_revoke_reason(revoked.reason),
            ended_family_id: None,
        });
    }
    let live: Vec<LiveFamily> = store.query(
        "SELECT current_jti, previous_jti, issued_at, rotated_at, last_traded_at \
         FROM refresh_token_families WHERE family_id = ?1 AND user_id = ?2",
        &[family_id, SqlValue::Text(presented.user_id.clone())],
    )?;
    let Some(live) = live.into_iter().next() else {
        // An account's delete takes its families' rows with it, so a gone account names itself.
        let user = read_user(store, &presented.user_id)?;
        return Ok(RefreshTrade::Refused {
            description: user
                .is_none()
                .then_some(OAuthErrorDescription::AccountDeleted),
            ended_family_id: None,
        });
    };
    let last_used = live.last_traded_at.unwrap_or(live.issued_at);
    if now.as_second() - last_used > UNUSED_FAMILY_LIMIT.as_secs() {
        revoke_family(
            store,
            &presented.family_id,
            FamilyRevokeReason::UnusedExpiry,
            now,
        )?;
        return Ok(RefreshTrade::Refused {
            description: Some(OAuthErrorDescription::UnusedSignIn),
            ended_family_id: Some(presented.family_id.clone()),
        });
    }
    if presented.jti == live.current_jti {
        let next_jti = mint_uuid_v7().to_string();
        let pair = mint_into_family(
            keys,
            &presented.user_id,
            &presented.jkt,
            &presented.family_id,
            &next_jti,
            now,
        )?;
        store.execute(
            "UPDATE refresh_token_families SET previous_jti = current_jti, current_jti = ?2, \
             rotated_at = ?3, last_traded_at = ?3 WHERE family_id = ?1",
            &[
                SqlValue::Text(presented.family_id.clone()),
                SqlValue::Text(next_jti),
                SqlValue::Integer(now.as_second()),
            ],
        )?;
        return Ok(RefreshTrade::Traded(pair));
    }
    let is_late_duplicate = live.previous_jti.as_deref() == Some(presented.jti.as_str())
        && live
            .rotated_at
            .is_some_and(|rotated_at| now.as_second() - rotated_at < ROTATION_OVERLAP.as_secs());
    if is_late_duplicate {
        // A copy of the current token, the same `jti`, so the family never moves to a token the
        // caller did not receive.
        let pair = mint_into_family(
            keys,
            &presented.user_id,
            &presented.jkt,
            &presented.family_id,
            &live.current_jti,
            now,
        )?;
        return Ok(RefreshTrade::Traded(pair));
    }
    revoke_family(
        store,
        &presented.family_id,
        FamilyRevokeReason::RefreshReuse,
        now,
    )?;
    Ok(RefreshTrade::Refused {
        description: Some(OAuthErrorDescription::ReusedSignIn),
        ended_family_id: Some(presented.family_id.clone()),
    })
}

/// Ends the live family `family_id` for `reason` at `now` inside the caller's step: its row is
/// deleted and its revoked row written. `false` when no live family had that id.
pub(crate) fn revoke_family<S: AccountStore>(
    store: &S,
    family_id: &str,
    reason: FamilyRevokeReason,
    now: Timestamp,
) -> Result<bool, AccountStoreError> {
    #[derive(Deserialize)]
    struct Ended {
        user_id: String,
    }

    let ended: Vec<Ended> = store.query(
        "DELETE FROM refresh_token_families WHERE family_id = ?1 RETURNING user_id",
        &[SqlValue::Text(family_id.to_owned())],
    )?;
    let Some(ended) = ended.into_iter().next() else {
        return Ok(false);
    };
    store.execute(
        "INSERT INTO revoked_token_families (family_id, user_id, revoked_at, reason) \
         VALUES (?1, ?2, ?3, ?4) ON CONFLICT(family_id) DO NOTHING",
        &[
            SqlValue::Text(family_id.to_owned()),
            SqlValue::Text(ended.user_id),
            SqlValue::Integer(now.as_second()),
            SqlValue::Text(reason.as_str().to_owned()),
        ],
    )?;
    Ok(true)
}

/// The cause a refused trade names for a family revoked as `reason`; a sign-out names none.
fn describe_revoke_reason(reason: FamilyRevokeReason) -> Option<OAuthErrorDescription> {
    match reason {
        FamilyRevokeReason::SignOut => None,
        FamilyRevokeReason::RefreshReuse | FamilyRevokeReason::CodeReuse => {
            Some(OAuthErrorDescription::ReusedSignIn)
        }
        FamilyRevokeReason::DeviceRevoked => Some(OAuthErrorDescription::MachineRemoved),
        FamilyRevokeReason::MachineKeyChanged => Some(OAuthErrorDescription::MachineKeyChanged),
        FamilyRevokeReason::UnusedExpiry => Some(OAuthErrorDescription::UnusedSignIn),
    }
}
