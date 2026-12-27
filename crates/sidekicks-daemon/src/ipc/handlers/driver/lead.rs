//! Resolve the folder, account and lead in one snapshot. A draft uses provider defaults while
//! a running session keeps its own model, mode and level.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::agent::provider_binding::EffortScope;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::driver::methods::{
    ProviderLeadRead, ProviderLeadReadRequest, ProviderLeadReadResponse,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::params_and_results::LeadReadParams;
use sidekicks_queue::provider_session::ProviderSessions;
use sidekicks_session::create::SessionCreation;
use sidekicks_session::permission_level::read_session_permission;
use sidekicks_session::readings::context::ContextReadings;
use sidekicks_session::run::agent::{read_composer_start, uses_provider_model};
use sidekicks_session::service::read_session_record;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::project::records::read_project_root_on;

use super::{DriverMethodReadError, DriverMethodSources};
use crate::daemon::machine_settings::file::MachineSettingsFile;

/// Registers the lead read. Fails the start if the method is already registered.
pub(crate) fn register_lead_read(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<DriverMethodSources>,
    creation: &Arc<SessionCreation>,
    file: &Arc<MachineSettingsFile>,
    readings: &Arc<ContextReadings>,
    sessions: &Arc<ProviderSessions>,
) -> Result<(), RegistrationError> {
    let sources = Arc::clone(sources);
    let creation = Arc::clone(creation);
    let file = Arc::clone(file);
    let readings = Arc::clone(readings);
    let sessions = Arc::clone(sessions);
    registry.register::<ProviderLeadRead, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&sources);
        let creation = Arc::clone(&creation);
        let file = Arc::clone(&file);
        let readings = Arc::clone(&readings);
        let sessions = Arc::clone(&sessions);
        async move {
            if let Some(source) = request.fresh_from_session_id {
                let bound =
                    session_read_bound(sources.read_damaged_from_sequence.as_ref(), &source, None);
                return Ok(creation
                    .hand_off_destination(source, bound, &request.provider)
                    .await?
                    .settings);
            }
            read_lead(&sources, &file, &readings, &sessions, request).await
        }
        .boxed()
    })
}

async fn read_lead(
    sources: &DriverMethodSources,
    file: &MachineSettingsFile,
    readings: &ContextReadings,
    sessions: &ProviderSessions,
    request: ProviderLeadReadRequest,
) -> Result<ProviderLeadReadResponse, HandlerError> {
    let driver = sources.providers.lookup(&request.provider)?;
    let provider = request.provider.clone();
    let session = request.session_id;
    let follows_default = request.provider_account_id.is_none() || session.is_some();
    let (account, (working_folder, place), current) = if let Some(id) = session {
        let scope = super::permission_scope(sources, id).await?;
        let folder = (
            scope.folder.working_folder.clone(),
            scope.folder.place.clone(),
        );
        if scope.lead.binding.provider_name == provider {
            (
                CurrentProviderAccount::Current(scope.account.clone()),
                folder,
                Some((scope, id)),
            )
        } else {
            let account = sources
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, DriverMethodReadError>(select_current_account(reader, &provider)?)
                })
                .await?;
            (account, folder, None)
        }
    } else {
        sources
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, DriverMethodReadError> {
                    let snapshot = reader.unchecked_transaction()?;
                    let folder = if let Some(project_id) = request.project_id {
                        read_project_root_on(&snapshot, &project_id)?
                            .map_or_default(|root| (Some(root.canonical_root), root.place))
                    } else {
                        (None, None)
                    };
                    let account = match request.provider_account_id {
                        Some(id) => CurrentProviderAccount::Current(id),
                        None => select_current_account(&snapshot, &provider)?,
                    };
                    Ok((account, folder, None))
                },
            )
            .await?
    };
    // A detached or moved project stays draftable. Send owns the repair prompt. Never start
    // a provider with an absent working directory just to preview its settings.
    let working_folder = match working_folder {
        Some(folder) if session.is_none() => {
            let path = match &place {
                Some(sidekicks_contracts::place::Place::Wsl(place)) => {
                    sidekicks_platforms::DistributionPath {
                        distro: place.distro.as_str().to_owned(),
                        linux_path: folder.to_string_lossy().into_owned(),
                    }
                    .windows_path()
                }
                _ => folder.clone(),
            };
            match tokio::fs::metadata(path).await {
                Ok(metadata) => metadata.is_dir().then_some(folder),
                Err(error) if sidekicks_std::missing_entry::is_missing_entry(&error) => None,
                Err(error) => return Err(HandlerError::Internal(Box::new(error))),
            }
        }
        folder => folder,
    };
    let provider_account_id = account.into_required()?;
    let settings = file.read().await?.settings;
    let knobs = settings.provider_knobs.knobs_of(&request.provider);
    let draft = if current.is_none() {
        Some(
            draft_credential(
                sources,
                &provider_account_id,
                &request.provider,
                follows_default,
            )
            .await?,
        )
    } else {
        None
    };
    let (requested_level, preview) = if let Some((scope, id)) = &current {
        let id = *id;
        let agent_id = scope.lead.agent_id;
        sources
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                Ok::<_, DriverMethodReadError>((
                    Some(read_session_permission(&snapshot, &id)?.requested),
                    uses_provider_model(&snapshot, &id, &agent_id)?,
                ))
            })
            .await?
    } else {
        (None, false)
    };
    // Promotion creates a binding before the provider has chosen its model and window.
    let reads_current_model = request.model_id.is_none();
    let (model_id, larger_window) = if reads_current_model && let Some((scope, _)) = &current {
        let binding = &scope.lead.binding;
        if preview {
            (None, None)
        } else {
            (Some(binding.model_id.clone()), binding.larger_window)
        }
    } else {
        (request.model_id, request.larger_window)
    };
    let mut lead = driver
        .read_lead(LeadReadParams {
            requested_level,
            place,
            provider_account_id: provider_account_id.clone(),
            working_folder,
            model_id,
            larger_window,
            auto_compact_percent: knobs.auto_compact_percent,
        })
        .await?
        .response;
    if let Some(before) = draft {
        if draft_credential(
            sources,
            &provider_account_id,
            &request.provider,
            follows_default,
        )
        .await?
            != before
        {
            return Err(DomainError::new(
                "Session settings changed",
                RefusalCode::SessionChangeRefused,
            )
            .into());
        }
        if before.1 != Some(ProviderAccountHealthState::Authenticated) {
            lead.modes
                .retain(|level| *level != PermissionLevel::Reviewed);
            if lead.permission_level == PermissionLevel::Reviewed {
                lead.permission_level =
                    sidekicks_provider::driver::session_control::StartingLevel::nearest_available(
                        PermissionLevel::Ask,
                        &lead.modes,
                        lead.sandbox_unavailable_reason.is_none(),
                    );
            }
        }
    }
    let mut current_reading = None;
    lead.effort_scope = Some(EffortScope {
        account: provider_account_id,
        conversation: current
            .as_ref()
            .and_then(|(scope, _)| scope.conversation.clone()),
    });
    if let Some((scope, id)) = current {
        if reads_current_model {
            sessions.reconcile_reviewed(id).await?;
        }
        // A choice may have landed while the provider was reading the model's settings.
        let agent_id = scope.lead.agent_id;
        let context = readings.clone();
        let bound = session_read_bound(sources.read_damaged_from_sequence.as_ref(), &id, None);
        let (record, kept, start) = sources
            .pool
            .read(ReadLength::Short, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                let record =
                    read_session_record(&snapshot, &id)?.ok_or_else(|| session_not_found(&id))?;
                let (pending, start) =
                    if reads_current_model && record.state != SessionState::Provisioning {
                        read_composer_start(&snapshot, &id, &agent_id, bound)?
                    } else {
                        (uses_provider_model(&snapshot, &id, &agent_id)?, None)
                    };
                if pending != preview {
                    return Err(DriverMethodReadError::from(DomainError::new(
                        "Session settings changed",
                        RefusalCode::SessionChangeRefused,
                    )));
                }
                let kept = if reads_current_model {
                    context.read_kept_if_unheld(&snapshot, id)?
                } else {
                    None
                };
                Ok((record, kept, start))
            })
            .await?;
        super::verify_permission_scope(sources, id, &scope).await?;
        if !scope.authenticated() {
            lead.modes
                .retain(|level| *level != PermissionLevel::Reviewed);
        }
        let binding = scope.lead.binding;
        lead.session_start = start;
        lead.permission_level = record.permission_level;
        lead.session_mode = record.session_mode;
        if reads_current_model {
            if !preview {
                if lead.model_id != binding.model_id || binding.larger_window.is_some() {
                    lead.larger_window = binding.larger_window;
                }
                lead.model_id = binding.model_id;
            }
            lead.effort = driver
                .observed_binding_for(&record.id, lead.model_id.as_str())
                .effort
                .or(binding.effort)
                .or(lead.effort);
            current_reading = readings.latest(&record.id, kept);
        }
    }
    // The session reading may come from another provider during a handover. Its publisher
    // already recorded those stops under the provider that produced them.
    readings.record_provider_stops(&request.provider, lead.compaction.as_ref());
    if let Some(reading) = current_reading {
        lead.compaction = reading
            .compaction
            .filter(|_| reading.provider == request.provider);
    }
    Ok(lead)
}

/// Verify the selected login on either side of a draft or workflow catalog request.
/// Fails if the provider no longer owns this account or the chosen default moved.
pub(super) async fn draft_credential(
    sources: &DriverMethodSources,
    account: &ProviderAccountId,
    provider: &ProviderId,
    follows_default: bool,
) -> Result<(CredentialGeneration, Option<ProviderAccountHealthState>), HandlerError> {
    let id = account.clone();
    let provider = provider.clone();
    Ok(sources
        .pool
        .read(ReadLength::Short, move |reader| {
            let row = query_registered_account(reader, &id)?
                .filter(|row| row.provider == provider)
                .ok_or_else(|| {
                    DomainError::new(
                        "The provider account is not registered",
                        RefusalCode::ProviderAccountNotFound,
                    )
                })?;
            if follows_default && !row.is_default {
                return Err(DriverMethodReadError::from(DomainError::new(
                    "Session settings changed",
                    RefusalCode::SessionChangeRefused,
                )));
            }
            Ok((row.credential_generation, row.health.map(|h| h.state)))
        })
        .await?)
}
