//! A provider's starting mode, the person's requested access and the level
//! available under the selected model's current policy.

use std::path::PathBuf;

use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::methods::ProviderLeadReadResponse;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use strum::VariantArray;

use crate::driver::contract::params_and_results::LeadReading;

/// What a new session's starting level is read for: the folder it starts in, and the model and
/// account it runs on, which may not run every level.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartingLevelParams {
    /// The provisioned session, whose place is already recorded.
    pub session_id: SessionId,
    /// The folder the session starts in, its worktree's root or the project's checkout, absolute.
    pub working_folder: PathBuf,
    /// The session's model.
    pub model: ProviderToken,
    /// A person's explicit choice, still subject to the provider's current allowed levels.
    pub requested_level: Option<PermissionLevel>,
    /// A hand-off must confirm the approved level. A refused read cannot authorize it.
    pub require_exact: bool,
    /// The account the session runs on, for a driver that reads the levels the account runs or
    /// reads the level's settings through the account's own environment.
    pub provider_account_id: ProviderAccountId,
}

/// The level and mode a new session starts at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StartingLevel {
    /// The explicit choice or the provider's personal default, before policy constraints.
    pub requested_level: PermissionLevel,
    /// The level the provider can use now.
    pub level: PermissionLevel,
    /// Plan where the provider itself would start planning, else Build.
    pub session_mode: SessionMode,
    /// The provider's own words where it refused the settings the level is read from, which the
    /// daemon posts once as the session's provider warning; `None` where it refused none, and
    /// where its refusal held no words, which posts no warning.
    pub provider_warning: Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
}

impl StartingLevel {
    /// A readable catalog alone cannot authorize automated review on this account.
    pub fn account_allows(mode: &str, authenticated: bool) -> bool {
        authenticated || mode != <&'static str>::from(PermissionLevel::Reviewed)
    }

    /// Limit the choices and the previewed default together. An existing session
    /// still reports the effective level committed by its permission owner.
    pub fn apply_account(lead: &mut ProviderLeadReadResponse, authenticated: bool) {
        lead.modes
            .retain(|level| Self::account_allows((*level).into(), authenticated));
        if !Self::account_allows(lead.permission_level.into(), authenticated) {
            lead.permission_level = Self::nearest_available(
                PermissionLevel::Ask,
                &lead.modes,
                lead.sandbox_unavailable_reason.is_none(),
            );
        }
    }

    /// Use the provider's starting controls from this one lead reading. Only
    /// an explicit level can replace the personal choice, subject to policy.
    pub fn from_lead(reading: LeadReading, requested: Option<PermissionLevel>) -> Self {
        let lead = reading.response;
        let level = requested.map_or(lead.permission_level, |requested| {
            StartingLevel::nearest_available(
                requested,
                &lead.modes,
                lead.sandbox_unavailable_reason.is_none(),
            )
        });
        Self {
            requested_level: requested.unwrap_or(reading.requested_level),
            level,
            session_mode: lead.session_mode,
            provider_warning: lead.provider_warning,
        }
    }

    /// Whether the provider allows this level on the selected account and model.
    pub fn is_available(
        requested: PermissionLevel,
        modes: &[PermissionLevel],
        sandbox_ready: bool,
    ) -> bool {
        modes.contains(&requested) && (requested != PermissionLevel::Sandboxed || sandbox_ready)
    }

    /// Chooses from the menu while keeping an unavailable sandbox visible but disabled.
    pub fn nearest_available(
        requested: PermissionLevel,
        modes: &[PermissionLevel],
        sandbox_ready: bool,
    ) -> PermissionLevel {
        Self::nearest_allowed(requested, |level| {
            Self::is_available(level, modes, sandbox_ready)
        })
    }

    /// Confirm that the closest choice actually exists before granting access.
    /// A draft can show Read-only when its settings failed, but a send needs proof.
    pub fn confirmed_level(
        requested: PermissionLevel,
        modes: &[PermissionLevel],
        sandbox_ready: bool,
    ) -> Option<PermissionLevel> {
        let level = Self::nearest_available(requested, modes, sandbox_ready);
        Self::is_available(level, modes, sandbox_ready).then_some(level)
    }

    /// The requested level if available, or the nearest more careful one the provider offers.
    pub fn nearest_allowed(
        requested: PermissionLevel,
        offers: impl Fn(PermissionLevel) -> bool,
    ) -> PermissionLevel {
        PermissionLevel::VARIANTS
            .iter()
            .rev()
            .copied()
            .skip_while(|level| *level != requested)
            .find(|&level| offers(level))
            .unwrap_or(PermissionLevel::Readonly)
    }

    /// A session starting at `level` in `session_mode` with no provider warning, as a test's
    /// driver answers it.
    #[cfg(any(test, feature = "test-support"))]
    pub fn new(level: PermissionLevel, session_mode: SessionMode) -> Self {
        Self {
            requested_level: level,
            level,
            session_mode,
            provider_warning: None,
        }
    }
}
