//! Only the signed-in account can issue a connection token. The public endpoint names the
//! caller and the computer it reaches. Its exact final path segment is the implicit assertion.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use pasetors::keys::AsymmetricSecretKey;
use pasetors::public;
use pasetors::version4::V4;
use serde::{Deserialize, Serialize};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::relay::negotiation::{RELAY_TOKEN_SECONDS, RelayConnectionToken};

use super::issuer::{AccessClaims, TokenIssueError, TokenKeys, build_claims, write_instant};

const AUDIENCE: &str = "relay-connect";

/// The actor's kind distinguishes a computer reaching another computer from a linked device.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Pair {
    /// The authenticated origin, including a computer reaching another computer.
    pub(crate) peer: PeerId,
    /// The listening machine.
    pub(crate) machine_id: MachineId,
}

/// Signing authority held by the account during negotiation alone.
pub(in crate::account) struct RelayConnectionTokenIssuer<'a>(&'a AsymmetricSecretKey<V4>);

impl Pair {
    /// A single URL-safe segment. No credential appears in the URL.
    fn assertion(&self) -> Result<String, TokenIssueError> {
        serde_json::to_vec(self)
            .map(|bytes| URL_SAFE_NO_PAD.encode(bytes))
            .map_err(|_error| TokenIssueError::Form)
    }

    fn device_id(&self) -> &str {
        match &self.peer {
            PeerId::Machine { machine_id } => machine_id.as_str(),
            PeerId::Device { device_id } => device_id.as_str(),
        }
    }

    /// Only the computer dialing its own pair gets a multiplexed listener.
    pub(crate) fn listener(&self) -> bool {
        matches!(&self.peer, PeerId::Machine { machine_id } if machine_id == &self.machine_id)
    }
}

impl TokenKeys {
    /// Supply the issuer from the same key material used by this account's signed-in routes.
    pub(in crate::account) fn connection_issuer(&self) -> RelayConnectionTokenIssuer<'_> {
        RelayConnectionTokenIssuer(&self.signing)
    }
}

impl RelayConnectionTokenIssuer<'_> {
    /// The token keeps the sign-in and access id so an intervening revocation also stops
    /// a pending upgrade. Only the relay audience and the original pair can accept it.
    pub(in crate::account) fn issue(
        &self,
        access: &AccessClaims,
        pair: &Pair,
        now: Timestamp,
    ) -> Result<(String, RelayConnectionToken), TokenIssueError> {
        let assertion = pair.assertion()?;
        let mut claims = build_claims(
            &access.user_id,
            &access.jkt,
            &access.jti,
            &access.family_id,
            &write_instant(now),
        )?;
        let lifetime =
            i64::try_from(RELAY_TOKEN_SECONDS).map_err(|_error| TokenIssueError::Form)?;
        let expiry = now.checked_add(SignedDuration::from_secs(lifetime))?;
        claims.audience(AUDIENCE)?;
        claims.expiration(&write_instant(expiry))?;
        claims.add_additional("deviceId", pair.device_id())?;
        claims.add_additional("machineId", pair.machine_id.as_str())?;
        let signed = public::sign(self.0, &claims, None, Some(assertion.as_bytes()))?;
        let token = RelayConnectionToken::new(signed).ok_or(TokenIssueError::Form)?;
        Ok((assertion, token))
    }
}
