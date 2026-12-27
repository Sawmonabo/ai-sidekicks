//! A refresh-token family's life: the trade that rotates its token (RFC 6749 §6), the 30-second
//! overlap that answers a late duplicate of the last trade, the end of a family unused for 90 days
//! (RFC 9700 §4.14.2), and the revoke every path that ends a family shares.

use jiff::{SignedDuration, Timestamp};
use serde::Deserialize;
use sidekicks_contracts::account::oauth::OAuthErrorDescription;
use sidekicks_contracts::account::sign_in::UNUSED_SIGN_IN_DAYS;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::mint_uuid_v7;

use crate::account::devices::{Change, Changes};
use crate::account::token::issuer::{
    FamilyOwner, RefreshClaims, TokenIssueError, TokenKeys, TokenPair, mint_into_family,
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
    /// A linked device lost access to the account.
    DeviceRevoked,
    /// A computer was removed and needs a new key before it can rejoin.
    MachineRemoved,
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
            Self::MachineRemoved => "machineRemoved",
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
    /// `invalid_grant`, naming its cause where one is known.
    Refused {
        /// The cause the reply names.
        description: Option<OAuthErrorDescription>,
    },
}

#[derive(Deserialize)]
struct RevokedFamily {
    reason: FamilyRevokeReason,
}

/// The enrollment and rotation state of a currently authorized token family.
#[derive(Deserialize)]
pub(in crate::account) struct LiveFamily {
    /// The enrolled machine, absent for a passkey sign-in on a device.
    pub(super) machine_id: Option<MachineId>,
    /// Only confirmation of a link can bind a device to a passkey sign-in.
    pub(super) device_id: Option<DeviceId>,
    current_jti: String,
    previous_jti: Option<String>,
    issued_at: i64,
    rotated_at: Option<i64>,
    last_traded_at: Option<i64>,
}

impl LiveFamily {
    /// Claim the original link grant. A lost reply has the same grace as a late
    /// duplicate refresh, and trading the grant always ends that grace.
    pub(in crate::account) fn initial_jti(
        &self,
        claimed_at: Option<i64>,
        now: Timestamp,
    ) -> Option<&str> {
        let in_time = claimed_at.is_none_or(|at| now.as_second() - at < ROTATION_OVERLAP.as_secs());
        (in_time && self.rotated_at.is_none()).then_some(&self.current_jti)
    }
}

/// Check the same durable sign-in for access and refresh. Its row must still exist,
/// belong to the token's user and key, and name a current enrollment when machine-bound.
/// A listed access token stays unusable even while its family remains live.
pub(in crate::account) fn live_family<S: AccountStore>(
    store: &S,
    family_id: &str,
    user_id: &str,
    jkt: &str,
    access_jti: Option<&str>,
) -> Result<Option<LiveFamily>, AccountStoreError> {
    Ok(store
        .query(
            "SELECT f.machine_id, f.device_id, f.current_jti, f.previous_jti, f.issued_at, \
                f.rotated_at, f.last_traded_at FROM refresh_token_families f \
         JOIN users u ON u.id = f.user_id \
         WHERE f.family_id = ?1 AND f.user_id = ?2 AND f.cnf_jkt = ?3 \
           AND NOT EXISTS (SELECT 1 FROM revoked_token_families WHERE family_id = ?1) \
           AND NOT EXISTS (SELECT 1 FROM revoked_jtis WHERE jti = ?4) \
           AND (f.machine_id IS NULL OR EXISTS (SELECT 1 FROM machines m \
                WHERE m.user_id = f.user_id AND m.machine_id = f.machine_id)) \
           AND (f.device_id IS NULL OR EXISTS (SELECT 1 FROM devices d \
                WHERE d.user_id = f.user_id AND d.device_id = f.device_id \
                AND d.revoked_at IS NULL))",
            &[
                SqlValue::Text(family_id.to_owned()),
                SqlValue::Text(user_id.to_owned()),
                SqlValue::Text(jkt.to_owned()),
                access_jti.map_or(SqlValue::Null, |jti| SqlValue::Text(jti.to_owned())),
            ],
        )?
        .pop())
}

/// Trades the opened refresh token `presented` at `now` inside the caller's step: every read and
/// the write that depends on it run here, with the new pair minted inside.
pub(in crate::account) fn trade_refresh_token<S: AccountStore>(
    store: &S,
    changes: &mut Changes,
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
        });
    }
    let Some(live) = live_family(
        store,
        &presented.family_id,
        &presented.user_id,
        &presented.jkt,
        None,
    )?
    else {
        // An account's delete takes its families' rows with it, so a gone account names itself.
        let user = read_user(store, &presented.user_id)?;
        return Ok(RefreshTrade::Refused {
            description: user
                .is_none()
                .then_some(OAuthErrorDescription::AccountDeleted),
        });
    };
    let last_used = live.last_traded_at.unwrap_or(live.issued_at);
    if now.as_second() - last_used > UNUSED_FAMILY_LIMIT.as_secs() {
        revoke_family(
            store,
            changes,
            &presented.family_id,
            FamilyRevokeReason::UnusedExpiry,
            now,
        )?;
        return Ok(RefreshTrade::Refused {
            description: Some(OAuthErrorDescription::UnusedSignIn),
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
        changes,
        &presented.family_id,
        FamilyRevokeReason::RefreshReuse,
        now,
    )?;
    Ok(RefreshTrade::Refused {
        description: Some(OAuthErrorDescription::ReusedSignIn),
    })
}

/// End all sign-ins bound to this enrollment. Device and machine ids occupy different
/// namespaces even when their text is the same.
pub(in crate::account) fn end_sign_ins(
    store: &impl AccountStore,
    changes: &mut Changes,
    user: &str,
    owner: FamilyOwner<'_>,
    reason: FamilyRevokeReason,
    now: Timestamp,
) -> Result<(), AccountStoreError> {
    #[derive(Deserialize)]
    struct Family {
        family_id: String,
    }
    let (sql, id) = match owner {
        FamilyOwner::Machine(id) => (
            "SELECT family_id FROM refresh_token_families WHERE user_id = ?1 AND machine_id = ?2",
            id,
        ),
        FamilyOwner::Device(id) => (
            "SELECT family_id FROM refresh_token_families WHERE user_id = ?1 AND device_id = ?2",
            id,
        ),
    };
    let families = store.query::<Family>(
        sql,
        &[
            SqlValue::Text(user.to_owned()),
            SqlValue::Text(id.to_owned()),
        ],
    )?;
    for family in families {
        revoke_family(store, changes, &family.family_id, reason, now)?;
    }
    Ok(())
}

/// Ends the live family `family_id` for `reason` at `now` inside the caller's step: its row is
/// deleted and its revoked row written. An already ended family stays ended.
pub(in crate::account) fn revoke_family<S: AccountStore>(
    store: &S,
    changes: &mut Changes,
    family_id: &str,
    reason: FamilyRevokeReason,
    now: Timestamp,
) -> Result<(), AccountStoreError> {
    #[derive(Deserialize)]
    struct Ended {
        user_id: String,
    }

    let ended: Vec<Ended> = store.query(
        "DELETE FROM refresh_token_families WHERE family_id = ?1 RETURNING user_id",
        &[SqlValue::Text(family_id.to_owned())],
    )?;
    let Some(ended) = ended.into_iter().next() else {
        return Ok(());
    };
    changes.record(&ended.user_id, Change::FamilyEnded(family_id.to_owned()));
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
    Ok(())
}

/// The cause a refused trade names for a family revoked as `reason`; a sign-out names none.
fn describe_revoke_reason(reason: FamilyRevokeReason) -> Option<OAuthErrorDescription> {
    match reason {
        FamilyRevokeReason::SignOut => None,
        FamilyRevokeReason::DeviceRevoked => Some(OAuthErrorDescription::DeviceRevoked),
        FamilyRevokeReason::RefreshReuse | FamilyRevokeReason::CodeReuse => {
            Some(OAuthErrorDescription::ReusedSignIn)
        }
        FamilyRevokeReason::MachineRemoved => Some(OAuthErrorDescription::MachineRemoved),
        FamilyRevokeReason::MachineKeyChanged => Some(OAuthErrorDescription::MachineKeyChanged),
        FamilyRevokeReason::UnusedExpiry => Some(OAuthErrorDescription::UnusedSignIn),
    }
}
