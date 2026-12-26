//! The account, model and permission choice a new session can actually use.
//! A hand-off checks the same destination again before its first message.

use std::borrow::Cow;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::account::record::ProviderAccountHealthState;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::directory::SessionLead as LeadSettings;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::{
    credential_guard, current_account_guard, select_current_account,
};
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{LeadReading, ListModelsParams};
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;
use sidekicks_provider::driver::session_control::{
    StartingLevel, StartingLevelParams, permission_level_not_offered,
};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};

use super::{SessionCreateError, SessionCreation};
use crate::directory::provider_port::{RunFolder, read_run_folder_on, run_folder_guard};
use crate::permission_level::{SessionPermission, read_session_permission_level};
use crate::run::agent::{SessionLead, lead_binding_guard, read_lead_revision, uses_provider_model};
use crate::run::stored_leg::{read_lead_binding_on, runtime_payer_guard};

/// Which choice governs the next step in the session.
pub(super) enum StartChoice {
    /// The draft's optional permission choice.
    Draft(Option<PermissionLevel>),
    /// The approved level at first activation.
    HandOff(PermissionLevel),
    /// The live session's own binding and current level before its seed.
    Seed,
}

/// The payer and model for activation or the first seed. The snapshot's
/// guards travel with the write so a stale result cannot authorize a send.
pub(super) struct StartTarget {
    id: SessionId,
    /// The lead recorded on the destination.
    pub(super) lead: SessionLead,
    payer: RegisteredAccount,
    folder: RunFolder,
    use_provider_model: bool,
    exact: bool,
    requested: Option<PermissionLevel>,
    /// The snapshot conditions to include in the activation or send.
    pub(super) guards: Vec<WriteStatement>,
}

impl StartTarget {
    /// A seed or a copy can have an existing conversation. The copy already owns
    /// its provider leg during provisioning. Fails on a read error.
    pub(super) fn read(
        snapshot: &rusqlite::Connection,
        id: SessionId,
        bound: i64,
        choice: StartChoice,
    ) -> Result<Self, SessionCreateError> {
        let can_resume = matches!(choice, StartChoice::Seed | StartChoice::Draft(_));
        let (lead, sequence, leg) = if can_resume {
            let stored = read_lead_binding_on(snapshot, &id, bound, None, true)?
                .ok_or_else(|| session_not_found(&id))?;
            (stored.lead, stored.sequence, stored.binding)
        } else {
            let (lead, sequence) =
                read_lead_revision(snapshot, &id, bound)?.ok_or_else(|| session_not_found(&id))?;
            (lead, sequence, None)
        };
        let provider = &lead.binding.provider_name;
        let mut guards = vec![lead_binding_guard(&id, sequence, bound)];
        if can_resume {
            guards.push(runtime_payer_guard(
                &id,
                &lead,
                bound,
                true,
                leg.as_ref()
                    .map(|leg| (&leg.id, &leg.spawn_config.provider_account_id)),
            ));
        }
        let account = if let Some(leg) = leg {
            leg.spawn_config.provider_account_id
        } else if let Some(pin) = &lead.binding.provider_account_id {
            pin.clone()
        } else {
            let selected = select_current_account(snapshot, provider)?.into_required()?;
            guards.push(current_account_guard(&selected, provider));
            selected
        };
        let payer = query_registered_account(snapshot, &account)?
            .filter(|row| row.provider == *provider)
            .ok_or_else(|| {
                DomainError::new(
                    "The provider account is not registered",
                    RefusalCode::ProviderAccountNotRegistered,
                )
            })?;
        let folder = read_run_folder_on(snapshot, id, None)?.ok_or_else(|| {
            DomainError::new(
                "The fresh session's folder is no longer attached.",
                RefusalCode::RepoMountNotFound,
            )
        })?;
        let (requested, exact) = match choice {
            StartChoice::Draft(requested) => (requested, false),
            StartChoice::HandOff(level) => (Some(level), true),
            StartChoice::Seed => {
                let stored = read_session_permission_level(snapshot, &id)?;
                guards.push(level_guard(id, stored));
                (Some(stored), true)
            }
        };
        let use_provider_model = !exact && uses_provider_model(snapshot, &id, &lead.agent_id)?;
        guards.push(run_folder_guard(id, folder.place.as_ref(), &folder.path));
        Ok(Self {
            id,
            lead,
            payer,
            guards,
            folder,
            use_provider_model,
            requested,
            exact,
        })
    }

    /// Check the actual destination at the selected level, preserving ordinary
    /// create defaults. Fails if a hand-off would change the approved choice.
    pub(super) async fn check(
        &mut self,
        creation: &SessionCreation,
    ) -> Result<(StartingLevel, SessionPermission), SessionCreateError> {
        let requested = self.requested;
        let binding = &self.lead.binding;
        let provider = &binding.provider_name;
        let starting = if self.use_provider_model {
            // The draft preview can be for a different folder or login. Check the
            // actual starting controls here without turning the reading into a pick.
            let (_, reading) = creation
                .read_initial_lead(
                    &self.payer,
                    self.folder.place.clone(),
                    self.folder.path.clone(),
                    None,
                    requested,
                )
                .await?;
            StartingLevel::from_lead(reading, requested)
        } else {
            let driver = creation.lead_driver(self.lead.agent_id, provider)?;
            if self.exact {
                creation
                    .check_destination_model(
                        driver.as_ref(),
                        self.id,
                        self.lead.agent_id,
                        &super::session_lead(binding),
                        &self.payer,
                        None,
                    )
                    .await?;
                creation.enabled_settings(provider).await?;
            }
            driver
                .read_starting_level(StartingLevelParams {
                    session_id: self.id,
                    working_folder: self.folder.path.clone(),
                    model: binding.model_id.clone(),
                    provider_account_id: self.payer.account_id.clone(),
                    requested_level: requested,
                    require_exact: self.exact,
                })
                .await?
        };
        let authenticated = self
            .payer
            .health
            .as_ref()
            .is_some_and(|h| h.state == ProviderAccountHealthState::Authenticated);
        let permission = SessionPermission::starting(
            requested.unwrap_or(starting.requested_level),
            starting.level,
            authenticated,
        );
        if self.exact {
            if let Some(level) = requested
                && level != permission.effective
            {
                return Err(permission_level_not_offered(level).into());
            }
            creation.enabled_settings(provider).await?;
        }
        self.guards.push(credential_guard(
            &self.payer.account_id,
            self.payer.credential_generation,
            permission.effective == PermissionLevel::Reviewed,
        ));
        Ok((starting, permission))
    }
}

/// The selected level must still be in force when the guarded write commits.
pub(super) fn level_guard(session: SessionId, level: PermissionLevel) -> WriteStatement {
    WriteStatement {
        sql: Cow::Borrowed(
            "SELECT 1 FROM sessions WHERE id = @sessionId AND permission_level = @level",
        ),
        bindings: StatementBindings::Named(vec![
            text_binding("@sessionId", session.text().as_str()),
            text_binding("@level", <&'static str>::from(level)),
        ]),
        expected_row_count: Some(1),
    }
}

/// The current recipient of a hand-off and the conditions on its first message.
pub struct SeedDestination {
    /// The provider the fresh session runs on now.
    pub provider: ProviderId,
    /// The execution place protected by the same folder guard as the seed.
    pub place: Option<Place>,
    /// Conditions to commit together with the seed and its completion event.
    pub guards: Vec<WriteStatement>,
}

impl SessionCreation {
    /// Require the selected model and window on the destination account. A
    /// provider can resolve a personal model without offering it in the catalog.
    /// Some catalogs encode a larger window directly in the model id.
    pub(super) async fn check_destination_model(
        &self,
        driver: &dyn ProviderDriver,
        id: SessionId,
        agent_id: AgentId,
        lead: &LeadSettings,
        payer: &RegisteredAccount,
        reading: Option<&LeadReading>,
    ) -> Result<(), SessionCreateError> {
        self.enabled_settings(&payer.provider).await?;
        let offered = reading
            .filter(|read| {
                read.response.model_id == lead.model_id
                    && read.response.larger_window == lead.larger_window
            })
            .and_then(|read| read.model_offered);
        let offered = match offered {
            Some(listed) => listed,
            None => driver
                .list_models(ListModelsParams {
                    independent_agent: None,
                    session_id: Some(id),
                    provider_account_id: Some(payer.account_id.clone()),
                })
                .await?
                .iter()
                .any(|row| {
                    row.id == lead.model_id && (lead.larger_window.is_none() || row.larger_window)
                }),
        };
        ProviderAxisInvalid::check_model_listed(agent_id, lead.model_id.as_str(), offered)
            .map_err(DriverError::from)?;
        Ok(())
    }

    /// Recheck the fresh session before queueing its seed, including retries
    /// after activation. Fails if the current destination cannot accept the level.
    pub async fn seed_destination(
        &self,
        id: SessionId,
        bound: i64,
    ) -> Result<SeedDestination, SessionCreateError> {
        let mut target = self
            .reads
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                StartTarget::read(&snapshot, id, bound, StartChoice::Seed)
            })
            .await?;
        target.check(self).await?;
        Ok(SeedDestination {
            provider: target.lead.binding.provider_name,
            place: target.folder.place,
            guards: target.guards,
        })
    }
}
