//! Resolve the folder, account and lead in one snapshot. A draft uses provider defaults while
//! a running session keeps its own model, mode and level.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::{
    CredentialGeneration, ProviderAccountHealthState, ProviderAccountId,
};
use sidekicks_contracts::provider::driver::methods::{
    ProviderLeadRead, ProviderLeadReadRequest, ProviderLeadReadResponse,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::controls::methods::PermissionLevel;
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
    let mut model_id = request.model_id;
    let mut larger_window = request.larger_window;
    let reads_current_model = model_id.is_none();
    if reads_current_model && let Some((scope, _)) = &current {
        let binding = &scope.lead.binding;
        model_id = Some(binding.model_id.clone());
        larger_window = binding.larger_window;
    }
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
    let requested_level = if let Some((_, id)) = &current {
        let id = *id;
        Some(
            sources
                .pool
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, DriverMethodReadError>(read_session_permission(reader, &id)?.requested)
                })
                .await?,
        )
    } else {
        None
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
        if !before.1 {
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
    if let Some(bound) = &lead.compaction {
        readings.record_provider_stops(
            request.provider,
            bound.bottom_stop_percent,
            bound.top_stop_percent,
        );
    }
    if let Some((scope, id)) = current {
        if reads_current_model {
            sessions.reconcile_reviewed(id).await?;
        }
        // A choice may have landed while the provider was reading the model's settings.
        let record = sources
            .pool
            .read(ReadLength::Short, move |reader| {
                Ok::<_, DriverMethodReadError>(
                    read_session_record(reader, &id)?.ok_or_else(|| session_not_found(&id))?,
                )
            })
            .await?;
        super::verify_permission_scope(sources, id, &scope).await?;
        if !scope.authenticated() {
            lead.modes
                .retain(|level| *level != PermissionLevel::Reviewed);
        }
        let binding = scope.lead.binding;
        lead.permission_level = record.permission_level;
        lead.session_mode = record.session_mode;
        if reads_current_model {
            lead.model_id = binding.model_id;
            lead.effort = driver
                .observed_binding_for(&record.id, lead.model_id.as_str())
                .effort
                .or(binding.effort)
                .or(lead.effort);
            lead.compaction = readings.compaction(&record.id).or(lead.compaction);
        }
    }
    Ok(lead)
}

// A draft has no runtime binding. Read the selected login on either side of
// the provider request, including when previewing another provider.
async fn draft_credential(
    sources: &DriverMethodSources,
    account: &ProviderAccountId,
    provider: &ProviderId,
    follows_default: bool,
) -> Result<(CredentialGeneration, bool), HandlerError> {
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
            Ok((
                row.credential_generation,
                row.health
                    .is_some_and(|h| h.state == ProviderAccountHealthState::Authenticated),
            ))
        })
        .await?)
}
