//! Only the signed-in account can issue a connection token. The public endpoint names the
//! caller and the computer it reaches. Its exact final path segment is the implicit assertion.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use jiff::{SignedDuration, Timestamp};
use pasetors::keys::{AsymmetricPublicKey, AsymmetricSecretKey};
use pasetors::token::UntrustedToken;
use pasetors::version4::V4;
use pasetors::{Public, public};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::channel::PeerId;
use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::relay::negotiation::{RELAY_TOKEN_SECONDS, RelayConnectionToken};

use super::issuer::{
    AccessClaims, TokenIssueError, TokenKeys, build_claims, build_rules, read_grant, write_instant,
};
use crate::server::router::SignedInUser;

const AUDIENCE: &str = "relay-connect";

/// The actor's kind distinguishes a computer reaching another computer from a linked device.
#[derive(Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Pair {
    /// The authenticated origin, including a computer reaching another computer.
    pub(crate) peer: PeerId,
    /// The listening machine.
    pub(crate) machine_id: MachineId,
}

/// Signing authority held by the account during negotiation alone.
pub(in crate::account) struct RelayConnectionTokenIssuer<'a>(&'a AsymmetricSecretKey<V4>);

/// The broker receives only the public key, never an issuer or the account's key set.
pub(crate) struct Verifier<'a>(&'a AsymmetricPublicKey<V4>);

impl Pair {
    /// An enrollment identifies exactly one caller, independent of its target.
    pub(in crate::account) fn identity(
        machine: Option<&MachineId>,
        device: Option<&sidekicks_contracts::trust_statement::DeviceId>,
    ) -> Option<PeerId> {
        match (machine, device) {
            (Some(id), None) => Some(PeerId::Machine {
                machine_id: id.clone(),
            }),
            (None, Some(id)) => Some(PeerId::Device {
                device_id: id.clone(),
            }),
            _ => None,
        }
    }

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
    /// Verify the relay-only grant independently of the signing authority.
    pub(in crate::account) fn connection_verifier(&self) -> Verifier<'_> {
        Verifier(&self.verifying)
    }

    /// Supply the issuer from the same key material used by this account's signed-in routes.
    pub(in crate::account) fn connection_issuer(&self) -> RelayConnectionTokenIssuer<'_> {
        RelayConnectionTokenIssuer(&self.signing)
    }
}

impl Verifier<'_> {
    /// Verify the assertion before decoding its names. Reconstruct only the signed-in
    /// identity for a fresh authorization check against the account writer.
    pub(crate) fn verify(
        &self,
        assertion: &str,
        token: &RelayConnectionToken,
        now: Timestamp,
    ) -> Option<(Pair, SignedInUser)> {
        let untrusted = UntrustedToken::<Public, V4>::try_from(token.as_str()).ok()?;
        let mut rules = build_rules();
        rules.validate_audience_with(AUDIENCE);
        let trusted =
            public::verify(self.0, &untrusted, &rules, None, Some(assertion.as_bytes())).ok()?;
        let claims = trusted.payload_claims()?;
        let access = read_grant(claims).ok()?;
        let pair: Pair = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(assertion).ok()?).ok()?;
        if now >= access.expires_at
            || pair.assertion().ok()? != assertion
            || claims.get_claim("deviceId")?.as_str()? != pair.device_id()
            || claims.get_claim("machineId")?.as_str()? != pair.machine_id.as_str()
        {
            return None;
        }
        let (machine_id, device_id) = match pair.peer.clone() {
            PeerId::Device { device_id } => (None, Some(device_id)),
            PeerId::Machine { machine_id } => (Some(machine_id), None),
        };
        Some((
            pair,
            SignedInUser {
                claims: access,
                machine_id,
                device_id,
            },
        ))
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

#[cfg(target_arch = "wasm32")]
impl crate::relay::Connection {
    /// The short-lived ticket is consumed only at upgrade. Reattaching an already
    /// open socket requires its original sign-in, even after credential rotation.
    pub(in crate::account) fn still_bound(
        &self,
        store: &impl crate::account_store::AccountStore,
    ) -> Result<bool, crate::account_store::AccountStoreError> {
        let Some(family) = super::refresh_family::live_family(
            store,
            &self.family,
            &self.user,
            &self.jkt,
            Some(&self.access),
        )?
        else {
            return Ok(false);
        };
        let Some(peer) = Pair::identity(family.machine_id.as_ref(), family.device_id.as_ref())
        else {
            return Ok(false);
        };
        Ok(peer == self.pair.peer)
    }
}
