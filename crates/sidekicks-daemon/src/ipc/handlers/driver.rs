//! The driver methods a client calls: each installed provider's models and modes, the commands an
//! agent's providers publish, and the provider sessions typed in a terminal that a provider's
//! shared service holds, with each one's provider words. A call that names a session is refused by
//! the session first, then the agent it names, then the binding, and only then by a driver; the
//! model list with no session previews one named account or each provider’s default. The terminal
//! sessions' list names none and is refused by none but a driver.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::{join_all, try_join_all};
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::provider::account::record::{
    ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::declaration::ProviderDeclarationText;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandListResponse,
};
use sidekicks_contracts::provider::driver::methods::{
    ProviderCommandList, ProviderCommandListRequest, ProviderModeList, ProviderModeListResponse,
    ProviderModeReport, ProviderModelList, ProviderModelListRequest, ProviderModelListResponse,
    ProviderModelReport, ProviderModelsFailed, ProviderModelsListed, ProviderModesFailed,
    ProviderModesListed, ProviderReadFailure,
};
use sidekicks_contracts::provider::hook::{
    ProviderHookCall, ProviderHookCallParams, ProviderHookCallResult,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::{
    PermissionLevel, ProviderTerminalSessionList, ProviderTerminalSessionListResponse,
    TerminalSessionProvider,
};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::wire::text::{FreeFormText, NulFreeText};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::agent::agent_not_found;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::resolver::select_current_account_with_health;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::capabilities::DriverCapabilityFlag;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    ListModelsParams, ListModesParams, ListProviderCommandsParams,
};
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::pricing::rule::RequestPricer;
use sidekicks_provider::pricing::store::HeldPriceList;
use sidekicks_queue::provider_session::controls::PermissionTarget;
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::driver_resolution::read_session_driver;
use sidekicks_session::run::live_bindings::{AgentBindingResolution, resolve_agent_bindings};
use sidekicks_session::run::stored_leg::read_lead_binding_on;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};

use crate::orchestration::session_directory::SessionDirectory;

pub(crate) mod installation;
pub(crate) mod lead;
pub(crate) mod rules;
pub(crate) mod settings;

/// What the driver methods read and act through.
pub(crate) struct DriverMethodSources {
    /// The read pool every read borrows a connection from.
    pub(crate) pool: Arc<DatabaseReadPool>,
    /// The registered drivers.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// The session directory, which lists the sessions a provider's shared service holds.
    pub(crate) directory: Arc<SessionDirectory>,
    /// Where each session's log reads stop while its history is damaged.
    pub(crate) read_damaged_from_sequence: Arc<DamagedFromSequenceReader>,
    /// The held price list, on which every model a provider lists is marked in use.
    pub(crate) price_list: Arc<PortRegistration<Arc<HeldPriceList>>>,
}

/// Why a driver method's read of a session did not answer: a refusal the caller reads by its code,
/// or a read that did not run, a fault in the daemon.
#[derive(Debug, thiserror::Error)]
pub(crate) enum DriverMethodReadError {
    /// The session is not one the daemon holds, or no driver answers its provider.
    #[error(transparent)]
    Refused(#[from] DomainError),
    /// SQLite refused the read, or a stored value does not read as its type.
    #[error("a driver method's read failed")]
    Read(#[from] rusqlite::Error),
    /// The read pool did not run the read.
    #[error("the read pool did not run a driver method's read")]
    Pool(#[from] DatabaseReadError),
}

// One provider's read of its catalog: the provider, the rule that prices its requests, and what
// the read answered.
struct CatalogRead {
    provider: ProviderId,
    pricer: Option<Arc<dyn RequestPricer>>,
    read: Result<Vec<ProviderModel>, DriverError>,
}

/// Registers `provider.model.list`, `provider.mode.list`, `provider.command.list`,
/// `provider.hook.call` and `provider.terminalSession.list` over `sources`. Fails the start when
/// one is already registered.
pub(crate) fn register_driver_methods(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<DriverMethodSources>,
) -> Result<(), RegistrationError> {
    let model_sources = Arc::clone(sources);
    registry.register::<ProviderModelList, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&model_sources);
        async move { list_models(&sources, request).await }.boxed()
    })?;
    let mode_sources = Arc::clone(sources);
    registry.register::<ProviderModeList, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&mode_sources);
        async move { list_modes(&sources, request.session_id).await }.boxed()
    })?;
    let command_sources = Arc::clone(sources);
    registry.register::<ProviderCommandList, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&command_sources);
        async move { list_provider_commands(&sources, request).await }.boxed()
    })?;
    let hook_providers = Arc::clone(&sources.providers);
    registry.register::<ProviderHookCall, _>(
        move |request: ProviderHookCallParams, context: HandlerContext| {
            let providers = Arc::clone(&hook_providers);
            async move { answer_hook_call(&providers, request, context).await }.boxed()
        },
    )?;
    let directory = Arc::clone(&sources.directory);
    let terminal_providers = Arc::clone(&sources.providers);
    registry.register::<ProviderTerminalSessionList, _>(
        move |_: EmptyPayload, _context: HandlerContext| {
            let directory = Arc::clone(&directory);
            let providers = Arc::clone(&terminal_providers);
            async move { list_terminal_sessions(&directory, &providers).await }.boxed()
        },
    )
}

// One call of a provider's hook command, answered by the driver the call names: the text the
// hook prints, empty where the driver has no hook of the event or the call was canceled, so the
// provider's call goes on as it would with no hook.
async fn answer_hook_call(
    providers: &ProviderRegistry,
    request: ProviderHookCallParams,
    context: HandlerContext,
) -> Result<ProviderHookCallResult, HandlerError> {
    let Some(origin) = context
        .hook_origin
        .filter(|origin| origin.provider() == &request.provider)
    else {
        return Err(DomainError::new(
            "The caller does not belong to the provider whose hook it named.",
            RefusalCode::AuthCallerRefused,
        )
        .into());
    };
    let driver = providers.lookup(origin.provider())?;
    let output = driver
        .answer_hook_command(
            origin,
            request.event.into_string(),
            request.input,
            context.cancellation,
        )
        .await;
    Ok(ProviderHookCallResult {
        output: NulFreeText::new(output)
            .map_err(|error| HandlerError::Internal(Box::new(error)))?,
    })
}

impl DriverMethodSources {
    /// The provider `session_id`'s lead runs on and its driver, once the session and its provider
    /// pass. Fails with [`DriverMethodReadError::Refused`] for a session the daemon does not hold
    /// or whose provider no driver answers, and as the read fails.
    pub(crate) async fn resolve_driver(
        &self,
        session_id: SessionId,
    ) -> Result<(ProviderId, Arc<dyn ProviderDriver>), DriverMethodReadError> {
        let (provider, _, driver) = read_session_driver::<DriverMethodReadError>(
            &self.pool,
            &self.providers,
            self.read_damaged_from_sequence.as_ref(),
            session_id,
        )
        .await?;
        Ok((provider, driver))
    }
}

// An explicit workflow payer selects only its own catalog. Otherwise list each provider, with the
// session’s provider first on its bound account. Without a session, use the provider table’s
// order, read against its current account. A provider whose bare command name no search found is
// not installed and is left out, and one whose read failed, a typed command path with nothing
// runnable at it or no account registered among them, carries its failure. Every model listed is
// marked in use on the held price list, so its prices are read from then on, and one whose row the
// held copy carries but prices at no rate for a speed the listing offers is fetched for at once.
async fn list_models(
    sources: &DriverMethodSources,
    request: ProviderModelListRequest,
) -> Result<ProviderModelListResponse, HandlerError> {
    let (session_id, lead, credential) = match request {
        ProviderModelListRequest::Catalog { session_id } => {
            let lead = match session_id {
                Some(id) => read_catalog_lead(sources, id).await?,
                None => None,
            };
            (session_id, lead, None)
        }
        ProviderModelListRequest::Binding { payer } => {
            sources.providers.lookup(&payer.provider_name)?;
            let credential = lead::draft_credential(
                sources,
                &payer.provider_account_id,
                &payer.provider_name,
                false,
            )
            .await?;
            check_catalog_sign_in(credential.1)?;
            (
                None,
                Some(CatalogLead {
                    provider: payer.provider_name.clone(),
                    payer: Some(payer.provider_account_id.clone()),
                }),
                Some((payer, credential)),
            )
        }
    };
    let reads = read_catalogs(sources, session_id, lead.as_ref()).await;
    if let Some((payer, before)) = credential
        && lead::draft_credential(
            sources,
            &payer.provider_account_id,
            &payer.provider_name,
            false,
        )
        .await?
            != before
    {
        return Err(settings_changed());
    }
    if let Some(price_list) = sources.price_list.port() {
        let listed = || {
            (reads.iter())
                .filter_map(|catalog| Some((&catalog.pricer, catalog.read.as_ref().ok()?)))
                .flat_map(|(pricer, models)| models.iter().map(move |model| (pricer, model)))
        };
        let model_ids: Vec<&str> = listed().map(|(_, model)| model.id.as_str()).collect();
        price_list.mark_in_use(&model_ids).await;
        let table = price_list.table();
        for (pricer, model) in listed() {
            // A model the copy lacks was reported as it was marked.
            let lacks_speed = pricer.as_ref().is_some_and(|pricer| {
                table.row(model.id.as_str()).is_some() && !pricer.prices_listed_model(&table, model)
            });
            if lacks_speed {
                price_list.report_missing(model.id.as_str());
            }
        }
    }
    if let Some(id) = session_id
        && read_catalog_lead(sources, id).await? != lead
    {
        return Err(settings_changed());
    }
    let providers = reads
        .into_iter()
        .filter_map(|catalog| {
            provider_outcome(
                catalog.provider,
                catalog.read,
                |provider_name, models| {
                    ProviderModelReport::Listed(ProviderModelsListed {
                        provider_name,
                        models,
                        failure: None,
                    })
                },
                |provider_name, failure| {
                    ProviderModelReport::Failed(ProviderModelsFailed {
                        provider_name,
                        failure,
                        models: None,
                    })
                },
            )
        })
        .collect();
    Ok(ProviderModelListResponse { providers })
}

async fn permission_scope(
    sources: &DriverMethodSources,
    id: SessionId,
) -> Result<PermissionTarget, HandlerError> {
    PermissionTarget::read(
        &sources.pool,
        sources.read_damaged_from_sequence.as_ref(),
        id,
    )
    .await?
    .ok_or_else(|| session_not_found(&id).into())
}

async fn verify_permission_scope(
    sources: &DriverMethodSources,
    id: SessionId,
    before: &PermissionTarget,
) -> Result<(), HandlerError> {
    if &permission_scope(sources, id).await? != before {
        return Err(settings_changed());
    }
    Ok(())
}

fn settings_changed() -> HandlerError {
    DomainError::new(
        "Session settings changed".to_owned(),
        RefusalCode::SessionChangeRefused,
    )
    .into()
}

// Each installed provider's levels, the session's own provider first and read against its bound
// account and the model the lead runs on now, every other one against this system alone; a
// provider whose bare command name no search found is not installed and is left out, and one whose
// read failed carries its failure.
async fn list_modes(
    sources: &DriverMethodSources,
    session_id: SessionId,
) -> Result<ProviderModeListResponse, HandlerError> {
    let scope = permission_scope(sources, session_id).await?;
    let drivers = drivers_own_first(sources, Some(&scope.lead.binding.provider_name));
    let reads = drivers.into_iter().map(|(provider, driver, own)| {
        let read = driver.list_modes(if own {
            ListModesParams {
                session_id: Some(session_id),
                provider_account_id: Some(scope.account.clone()),
                model: Some(scope.lead.binding.model_id.clone()),
            }
        } else {
            ListModesParams {
                session_id: None,
                provider_account_id: None,
                model: None,
            }
        });
        async move { (provider.clone(), read.await) }
    });
    let reads = join_all(reads).await;
    verify_permission_scope(sources, session_id, &scope).await?;
    let providers = reads
        .into_iter()
        .filter_map(|(provider_name, mut read)| {
            if provider_name == scope.lead.binding.provider_name
                && !scope.authenticated()
                && let Ok(modes) = &mut read
            {
                modes.retain(|mode| {
                    mode.id.as_str() != <&'static str>::from(PermissionLevel::Reviewed)
                });
            }
            provider_outcome(
                provider_name,
                read,
                |provider_name, modes| {
                    ProviderModeReport::Listed(ProviderModesListed {
                        provider_name,
                        modes,
                        failure: None,
                    })
                },
                |provider_name, failure| {
                    ProviderModeReport::Failed(ProviderModesFailed {
                        provider_name,
                        failure,
                        modes: None,
                    })
                },
            )
        })
        .collect();
    Ok(ProviderModeListResponse { providers })
}

// Refused in order: the session, then an agent the log names nowhere, then an agent with no live
// binding; then every binding is admitted (its driver and flag) before any is read, and the reads
// run together, answered in the agent's binding order.
async fn list_provider_commands(
    sources: &DriverMethodSources,
    request: ProviderCommandListRequest,
) -> Result<ProviderCommandListResponse, HandlerError> {
    let ProviderCommandListRequest {
        session_id,
        agent_id,
    } = request;
    let read_bound = session_read_bound(
        sources.read_damaged_from_sequence.as_ref(),
        &session_id,
        None,
    );
    let resolution = sources
        .pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, DriverMethodReadError> {
                if !session_exists(reader, &session_id)? {
                    return Ok(None);
                }
                Ok(Some(resolve_agent_bindings(
                    reader,
                    &session_id,
                    &agent_id,
                    read_bound,
                )?))
            },
        )
        .await?;
    let bindings = match resolution {
        None => return Err(session_not_found(&session_id).into()),
        Some(AgentBindingResolution::UnknownAgent {}) => {
            return Err(agent_not_found(&agent_id).into());
        }
        Some(AgentBindingResolution::NoLiveBinding {}) => {
            return Err(no_live_binding(json!({ "agentId": agent_id })).into());
        }
        Some(AgentBindingResolution::Bound(bindings)) => bindings,
    };
    let admitted = bindings
        .into_iter()
        .map(|binding| {
            let driver = sources.providers.lookup(&binding.provider_name)?;
            sources.providers.check_capability(
                &binding.provider_name,
                DriverCapabilityFlag::ProviderCommands,
            )?;
            Ok((driver, binding))
        })
        .collect::<Result<Vec<_>, DomainError>>()?;
    let groups = try_join_all(admitted.into_iter().map(|(driver, binding)| async move {
        driver
            .list_provider_commands(ListProviderCommandsParams {
                session_id,
                binding_id: binding.binding_id,
                binding: ProviderCommandBinding {
                    provider_name: binding.provider_name,
                    provider_account_id: binding.provider_account_id,
                },
                run_id: binding.run_id,
            })
            .await
    }))
    .await?;
    Ok(ProviderCommandListResponse {
        bindings: BoundedVec::new(groups).expect("an agent with a live binding has a group"),
    })
}

// The sessions typed in a terminal that a provider's shared service holds, in the table's order,
// with the name and resume command of each provider that has one; a driver's failed list fails the
// call under its own code, so a service that is on never reads as holding none.
async fn list_terminal_sessions(
    directory: &SessionDirectory,
    providers: &ProviderRegistry,
) -> Result<ProviderTerminalSessionListResponse, HandlerError> {
    let sessions = directory.read_shared_service_sessions().await?;
    let mut terminal_providers = Vec::new();
    for (provider, _) in providers.drivers() {
        if !sessions.iter().any(|session| session.provider == *provider) {
            continue;
        }
        let descriptor = providers.descriptor(provider)?;
        terminal_providers.push(TerminalSessionProvider {
            provider: provider.clone(),
            name: declaration_text(descriptor.name),
            resume_command: declaration_text(descriptor.terminal_resume_command),
        });
    }
    Ok(ProviderTerminalSessionListResponse {
        sessions,
        providers: terminal_providers,
    })
}

impl From<DriverMethodReadError> for HandlerError {
    fn from(error: DriverMethodReadError) -> Self {
        match error {
            DriverMethodReadError::Refused(refusal) => Self::Refused(refusal),
            fault @ (DriverMethodReadError::Read(_) | DriverMethodReadError::Pool(_)) => {
                Self::Internal(Box::new(fault))
            }
        }
    }
}

#[derive(PartialEq, Eq)]
struct CatalogLead {
    provider: ProviderId,
    payer: Option<ProviderAccountId>,
}

// The session selects the installation for every catalog. Its own provider uses the payer of
// the resumable conversation, falling back to the pin or current account before first use.
async fn read_catalogs(
    sources: &DriverMethodSources,
    session_id: Option<SessionId>,
    lead: Option<&CatalogLead>,
) -> Vec<CatalogRead> {
    let drivers = drivers_own_first(sources, lead.map(|lead| &lead.provider));
    let reads = drivers
        .into_iter()
        .filter(|(_, _, own)| session_id.is_some() || lead.is_none() || *own)
        .map(|(provider, driver, own)| async move {
            let read = async {
                let provider_account_id = if session_id.is_none() && lead.is_none() {
                    Some(catalog_account(&sources.pool, provider.clone()).await?)
                } else {
                    lead.filter(|_| own).and_then(|lead| lead.payer.clone())
                };
                driver
                    .list_models(ListModelsParams {
                        independent_agent: None,
                        session_id,
                        provider_account_id,
                    })
                    .await
            };
            CatalogRead {
                provider: provider.clone(),
                pricer: driver.request_pricer(),
                read: read.await,
            }
        });
    join_all(reads).await
}

// A provider may return a catalog after sign-out. Keep that provider on the ordinary failed-read
// retry path and pin the listed account to the one whose sign-in was observed.
async fn catalog_account(
    pool: &DatabaseReadPool,
    provider: ProviderId,
) -> Result<ProviderAccountId, DriverError> {
    let reading = pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, DriverMethodReadError> {
                Ok(select_current_account_with_health(reader, &provider)?)
            },
        )
        .await
        .map_err(|error| DriverError::Internal(Box::new(error)))?;
    if let Some((account, health)) = reading {
        check_catalog_sign_in(health)?;
        Ok(account)
    } else {
        CurrentProviderAccount::NoneRegistered.into_required()
    }
}

fn check_catalog_sign_in(health: Option<ProviderAccountHealthState>) -> Result<(), DomainError> {
    if health == Some(ProviderAccountHealthState::ReauthRequired) {
        return Err(DomainError::new(
            "Sign in again to list models.",
            RefusalCode::ProviderAccountNotAuthenticated,
        ));
    }
    Ok(())
}

// A session without a lead still lists the installed providers. Only a missing session is
// refused. Read the lead and its resumable account together, as for permission levels.
async fn read_catalog_lead(
    sources: &DriverMethodSources,
    session_id: SessionId,
) -> Result<Option<CatalogLead>, HandlerError> {
    let read_bound = session_read_bound(
        sources.read_damaged_from_sequence.as_ref(),
        &session_id,
        None,
    );
    Ok(sources
        .pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, DriverMethodReadError> {
                let snapshot = reader.unchecked_transaction()?;
                if !session_exists(&snapshot, &session_id)? {
                    return Err(session_not_found(&session_id).into());
                }
                let stored = read_lead_binding_on(&snapshot, &session_id, read_bound, None, true)?;
                Ok(stored.map(|stored| CatalogLead {
                    provider: stored.lead.binding.provider_name,
                    payer: stored
                        .binding
                        .map(|leg| leg.spawn_config.provider_account_id)
                        .or(stored.lead.binding.provider_account_id),
                }))
            },
        )
        .await?)
}

fn drivers_own_first<'sources>(
    sources: &'sources DriverMethodSources,
    own_provider: Option<&ProviderId>,
) -> Vec<(
    &'sources ProviderId,
    &'sources Arc<dyn ProviderDriver>,
    bool,
)> {
    let mut drivers: Vec<_> = sources
        .providers
        .drivers()
        .map(|(provider, driver)| (provider, driver, Some(provider) == own_provider))
        .collect();
    // Stable, so the rest keep the table's order.
    drivers.sort_by_key(|(_, _, own)| !*own);
    drivers
}

// One provider's outcome of a read of its models or modes: `listed` with what it read, or `failed`
// with why the read failed; `None` for a provider whose bare command name no search found, which
// is not installed.
fn provider_outcome<Read, Report>(
    provider_name: ProviderId,
    read: Result<Read, DriverError>,
    listed: impl FnOnce(ProviderId, Read) -> Report,
    failed: impl FnOnce(ProviderId, ProviderReadFailure) -> Report,
) -> Option<Report> {
    match read {
        Ok(read) => Some(listed(provider_name, read)),
        Err(DriverError::ExecutableUnresolvable(unresolvable))
            if unresolvable.is_not_installed() =>
        {
            None
        }
        Err(
            failure @ (DriverError::Refused(_)
            | DriverError::ExecutableUnresolvable(_)
            | DriverError::ModelCatalogUnreadable(_)
            | DriverError::ProviderAxisInvalid(_)
            | DriverError::Unanswered(_)
            | DriverError::SteerTurnEnded(_)
            | DriverError::RunRefused(_)
            | DriverError::CapabilityProbe(_)
            | DriverError::RuleNotKept(_)
            | DriverError::SkillNotListed(_)
            | DriverError::NoPersonServerEntry(_)
            | DriverError::SignInFailed(_)
            | DriverError::SessionTurnInFlight { .. }
            | DriverError::Internal(_)),
        ) => {
            let failure = read_failure(&provider_name, failure);
            Some(failed(provider_name, failure))
        }
    }
}

// What one provider's failed read of its models or modes shows: its refusal's code and the
// provider's words, or `provider.unavailable` for a fault inside the driver, which the service log
// keeps.
fn read_failure(provider: &ProviderId, failed: DriverError) -> ProviderReadFailure {
    match HandlerError::from(failed) {
        HandlerError::Refused(refusal) => ProviderReadFailure {
            code: refusal.code.as_str().to_owned(),
            provider_failure_detail: refusal
                .detail
                .as_ref()
                .and_then(|detail| detail.get("providerFailureDetail"))
                .and_then(Value::as_str)
                .and_then(|detail| FreeFormText::new(detail.to_owned()).ok()),
        },
        fault @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
            tracing::warn!(
                provider = provider.as_str(),
                error = &fault as &(dyn std::error::Error + 'static),
                "a provider's models or modes could not be read"
            );
            ProviderReadFailure {
                code: RefusalCode::ProviderUnavailable.as_str().to_owned(),
                provider_failure_detail: None,
            }
        }
    }
}

// A descriptor's fixed words on the wire; the provider table's build check holds them to the
// declaration text's rules.
fn declaration_text(text: &'static str) -> ProviderDeclarationText {
    ProviderDeclarationText::new(text.to_owned())
        .expect("the provider table's build check holds a descriptor's words")
}

// The refusal of a call whose agent has no live binding: none was started, or its process is
// gone.
fn no_live_binding(detail: Value) -> DomainError {
    DomainError::new(
        "No live provider binding serves that request",
        RefusalCode::ProviderUnavailable,
    )
    .with_detail(detail)
}

#[cfg(test)]
mod tests;
