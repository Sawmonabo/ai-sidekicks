//! Resolve access on the payer and model that will run the session. The event
//! sequence identifies a binding, independently of a new resume handle or checkpoint.

use std::error::Error;
use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::binding::{AgentProviderBinding, ProviderToken};
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::{
    credential_guard, current_account_guard, select_current_account,
};
use sidekicks_provider::driver::command_sandbox::sandbox_not_offered;
use sidekicks_provider::driver::contract::params_and_results::ListModesParams;
use sidekicks_provider::driver::session_control::{
    PermissionCheck, RequestedEffort, SelectedModel, StartingLevel, conversation_key,
    permission_level_not_offered,
};
use sidekicks_provider::port::session_level_follower::SessionLevelFollower;
use sidekicks_session::permission_level::SessionPermission;
use sidekicks_session::run::agent::{SessionLead, lead_binding_guard};
use sidekicks_session::run::stored_leg::{read_lead_binding_on, runtime_payer_guard};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use sidekicks_workspace::working_folder::{SessionWorkingFolder, read_working_folder};

use super::{ProviderSessionError, ProviderSessions};

/// The lead's capability scope. An opening can name a destination before its binding lands.
#[derive(Clone, PartialEq)]
pub struct PermissionTarget {
    /// The model, provider and lead agent.
    pub lead: SessionLead,
    /// The actual payer on the leg, falling back to the pin or current account before first use.
    pub account: ProviderAccountId,
    /// Opaque identity of the provider conversation, stable across resumptions.
    pub conversation: Option<ProviderToken>,
    /// The working folder and execution place.
    pub folder: SessionWorkingFolder,
    sequence: i64,
    pub(super) leg: Option<RuntimeBindingId>,
    opening: bool,
    generation: Option<CredentialGeneration>,
    authenticated: bool,
}

impl PermissionTarget {
    /// Read the current scope in one transaction. Fails on a database or folder read error.
    pub async fn read(
        pool: &DatabaseReadPool,
        damaged: &DamagedFromSequenceReader,
        id: SessionId,
    ) -> Result<Option<Self>, ProviderSessionError> {
        Self::read_for(pool, damaged, id, None).await
    }

    async fn read_for(
        pool: &DatabaseReadPool,
        damaged: &DamagedFromSequenceReader,
        id: SessionId,
        opening: Option<(&SessionLead, &ProviderAccountId)>,
    ) -> Result<Option<Self>, ProviderSessionError> {
        let bound = session_read_bound(damaged, &id, None);
        let destination = opening.map(|(lead, payer)| (lead.clone(), payer.clone()));
        pool.read(ReadLength::Short, move |reader| {
            let snapshot = reader.unchecked_transaction()?;
            let Some(stored) = read_lead_binding_on(&snapshot, &id, bound, None, true)? else {
                return Ok(None);
            };
            let opening = destination.is_some();
            let conversation = stored
                .binding
                .as_ref()
                .filter(|_| !opening)
                .and_then(|leg| leg.resume_handle.as_deref())
                .map(conversation_key);
            let (lead, account, leg) = if let Some((lead, account)) = destination {
                (lead, account, None)
            } else if let Some(leg) = stored.binding {
                (
                    stored.lead,
                    leg.spawn_config.provider_account_id,
                    Some(leg.id),
                )
            } else {
                let account = match stored.lead.binding.provider_account_id.clone() {
                    Some(account) => account,
                    None => select_current_account(&snapshot, &stored.lead.binding.provider_name)?
                        .into_required()?,
                };
                (stored.lead, account, None)
            };
            let registered = query_registered_account(&snapshot, &account)?
                .filter(|row| row.provider == lead.binding.provider_name);
            let authenticated = registered
                .as_ref()
                .and_then(|row| row.health.as_ref())
                .is_some_and(|health| health.state == ProviderAccountHealthState::Authenticated);
            let folder = read_working_folder(&snapshot, &id).map_err(|cause| {
                ProviderSessionError::Compose {
                    session_id: id,
                    cause: Box::new(cause),
                }
            })?;
            Ok(Some(Self {
                lead,
                account,
                folder,
                sequence: stored.sequence,
                conversation,
                leg,
                opening,
                generation: registered.map(|row| row.credential_generation),
                authenticated,
            }))
        })
        .await
    }

    /// A catalog can still be readable after sign-out. Its modes cannot grant access.
    pub fn authenticated(&self) -> bool {
        self.authenticated
    }

    /// A first launch needs a registered credential even if its health is still unknown.
    pub(in crate::provider_session) fn is_first_opening(
        &self,
        lead: &SessionLead,
        account: &ProviderAccountId,
    ) -> bool {
        self.leg.is_none()
            && self.generation.is_some()
            && self.lead == *lead
            && self.account == *account
    }

    pub(super) fn check(
        &self,
        sessions: &ProviderSessions,
        id: SessionId,
        level: PermissionLevel,
        selection: Option<&AgentProviderBinding>,
    ) -> PermissionCheck {
        let binding = selection.unwrap_or(&self.lead.binding);
        let pool = Arc::clone(&sessions.deps.pool);
        let damaged = Arc::clone(&sessions.deps.read_damaged_from_sequence);
        let original = Arc::new(self.clone());
        PermissionCheck::selection(
            level,
            self.account.clone(),
            SelectedModel {
                model: binding.model_id.as_str().to_owned(),
                effort: binding.effort.clone().map(RequestedEffort::from_token),
                larger_window: binding.larger_window,
            },
            selection.is_some(),
            move || {
                let pool = Arc::clone(&pool);
                let damaged = Arc::clone(&damaged);
                let original = Arc::clone(&original);
                async move {
                    let opening = original
                        .opening
                        .then_some((&original.lead, &original.account));
                    let current = Self::read_for(&pool, damaged.as_ref(), id, opening).await;
                    matches!(current, Ok(Some(value)) if &value == original.as_ref())
                }
                .boxed()
            },
        )
    }

    /// Require this binding, payer and credential generation at the time of the write.
    pub(in crate::provider_session) fn guard(
        &self,
        sessions: &ProviderSessions,
        id: SessionId,
        changes: &mut Vec<WriteStatement>,
    ) {
        let Some(generation) = self.generation else {
            return;
        };
        let bound =
            session_read_bound(sessions.deps.read_damaged_from_sequence.as_ref(), &id, None);
        changes.push(lead_binding_guard(&id, self.sequence, bound));
        if !self.opening {
            changes.push(runtime_payer_guard(
                &id,
                &self.lead,
                bound,
                true,
                self.leg.as_ref().map(|leg| (leg, &self.account)),
            ));
            if self.leg.is_none() && self.lead.binding.provider_account_id.is_none() {
                changes.push(current_account_guard(
                    &self.account,
                    &self.lead.binding.provider_name,
                ));
            }
        }
        changes.push(credential_guard(
            &self.account,
            generation,
            self.authenticated(),
        ));
    }
}

impl ProviderSessions {
    pub(super) async fn review_target(
        &self,
        id: SessionId,
        opening: Option<(&SessionLead, &ProviderAccountId)>,
    ) -> Result<Option<PermissionTarget>, ProviderSessionError> {
        let target = PermissionTarget::read_for(
            &self.deps.pool,
            self.deps.read_damaged_from_sequence.as_ref(),
            id,
            opening,
        )
        .await?;
        Ok(target.filter(|target| {
            target.opening
                || self
                    .opened_provider(id)
                    .is_none_or(|provider| provider == target.lead.binding.provider_name)
        }))
    }

    /// Refuse the result of a provider call if its scope changed while it ran.
    pub(in crate::provider_session) async fn verify_scope(
        &self,
        id: SessionId,
        target: Option<&PermissionTarget>,
    ) -> Result<(), ProviderSessionError> {
        if let Some(target) = target {
            let opening = target.opening.then_some((&target.lead, &target.account));
            if self.review_target(id, opening).await?.as_ref() != Some(target) {
                return Err(PermissionCheck::expired().into());
            }
        }
        Ok(())
    }

    /// Keep the target for an explicit change only if this exact level was offered.
    pub(super) async fn require_level(
        &self,
        id: SessionId,
        stored: SessionPermission,
        level: PermissionLevel,
    ) -> Result<PermissionTarget, ProviderSessionError> {
        let (effective, scope) = self
            .read_scoped_level(id, None, stored, level, None)
            .await?;
        scope
            .filter(|_| effective == level)
            .ok_or_else(|| permission_level_not_offered(level).into())
    }

    // An unknown reading cannot restore access, including Ask over a known read-only limit.
    pub(super) async fn read_scoped_level(
        &self,
        id: SessionId,
        opening: Option<(&SessionLead, &ProviderAccountId)>,
        stored: SessionPermission,
        requested: PermissionLevel,
        model: Option<&ProviderToken>,
    ) -> Result<(PermissionLevel, Option<PermissionTarget>), ProviderSessionError> {
        let fallback = if stored.effective == PermissionLevel::Readonly {
            PermissionLevel::Readonly
        } else {
            PermissionLevel::Ask
        };
        let Some(target) =
            self.review_target(id, opening)
                .await?
                .filter(|target| match requested {
                    PermissionLevel::Sandboxed => target.generation.is_some(),
                    PermissionLevel::Readonly
                    | PermissionLevel::Ask
                    | PermissionLevel::Reviewed
                    | PermissionLevel::Yolo => target.authenticated(),
                })
        else {
            return Ok((fallback, None));
        };
        let binding = &target.lead.binding;
        let Ok(driver) = self.deps.providers.lookup(&binding.provider_name) else {
            return Ok((fallback, None));
        };
        let Ok(modes) = driver
            .list_modes(ListModesParams {
                session_id: Some(id),
                provider_account_id: Some(target.account.clone()),
                model: Some(model.unwrap_or(&binding.model_id).clone()),
            })
            .await
        else {
            return Ok((fallback, None));
        };
        if self.review_target(id, opening).await?.as_ref() != Some(&target) {
            return Ok((fallback, None));
        }
        if requested == PermissionLevel::Sandboxed
            && let Some(reason) = modes
                .iter()
                .find(|mode| mode.id.as_str() == <&str>::from(requested))
                .and_then(|mode| mode.unavailable_reason.as_ref())
        {
            return Err(sandbox_not_offered(reason).into());
        }
        let effective = StartingLevel::nearest_allowed(requested, |level| {
            let name = <&'static str>::from(level);
            modes
                .iter()
                .any(|mode| mode.id.as_str() == name && mode.unavailable_reason.is_none())
        });
        Ok((effective, Some(target)))
    }
}

impl SessionLevelFollower for ProviderSessions {
    fn reconcile_reviewed(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            let Ok(_hold) = self.deps.transition_lock.try_acquire(session_id) else {
                return Ok(());
            };
            self.refuse_ended(session_id).await?;
            self.check_reviewed(session_id, None).await?;
            Ok(())
        }
        .boxed()
    }

    fn follow_reported_level(
        &self,
        session_id: SessionId,
    ) -> BoxFuture<'_, Result<(), Box<dyn Error + Send + Sync>>> {
        async move {
            self.follow_reported_level(session_id)
                .await
                .map_err(|failure| Box::new(failure) as Box<dyn Error + Send + Sync>)
        }
        .boxed()
    }
}
