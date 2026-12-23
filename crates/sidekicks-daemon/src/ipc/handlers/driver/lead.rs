//! Resolve the folder, account and lead in one snapshot. A draft uses provider defaults while
//! a running session keeps its own model, mode and level.

use std::sync::Arc;

use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::methods::{
    ProviderLeadRead, ProviderLeadReadRequest, ProviderLeadReadResponse,
};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::account::registry::record::query_registered_account;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::params_and_results::LeadReadParams;
use sidekicks_session::readings::context::ContextReadings;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::service::read_session_record;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::project::records::read_project_root_on;
use sidekicks_workspace::working_folder::{WorkingFolderReadError, read_working_folder};

use super::{DriverMethodReadError, DriverMethodSources};
use crate::daemon::machine_settings::file::MachineSettingsFile;

/// Registers the lead read. Fails the start if the method is already registered.
pub(crate) fn register_lead_read(
    registry: &mut MethodRegistryBuilder,
    sources: &Arc<DriverMethodSources>,
    file: &Arc<MachineSettingsFile>,
    readings: &Arc<ContextReadings>,
) -> Result<(), RegistrationError> {
    let sources = Arc::clone(sources);
    let file = Arc::clone(file);
    let readings = Arc::clone(readings);
    registry.register::<ProviderLeadRead, _>(move |request, _context: HandlerContext| {
        let sources = Arc::clone(&sources);
        let file = Arc::clone(&file);
        let readings = Arc::clone(&readings);
        async move { read_lead(&sources, &file, &readings, request).await }.boxed()
    })
}

async fn read_lead(
    sources: &DriverMethodSources,
    file: &MachineSettingsFile,
    readings: &ContextReadings,
    request: ProviderLeadReadRequest,
) -> Result<ProviderLeadReadResponse, HandlerError> {
    let driver = sources.providers.lookup(&request.provider)?;
    let provider = request.provider.clone();
    let session = request.session_id.map(|id| {
        let bound = session_read_bound(sources.read_damaged_from_sequence.as_ref(), &id, None);
        (id, bound)
    });
    let (account, (working_folder, place), current) = sources
        .pool
        .read(
            ReadLength::Short,
            move |reader| -> Result<_, DriverMethodReadError> {
                let snapshot = reader.unchecked_transaction()?;
                let mut current = None;
                let folder = if let Some((id, bound)) = session {
                    let lead = read_session_lead(&snapshot, &id, bound)?
                        .ok_or_else(|| session_not_found(&id))?;
                    let workspace =
                        read_working_folder(&snapshot, &id).map_err(|error| match error {
                            WorkingFolderReadError::Refused(refusal) => {
                                DriverMethodReadError::Refused(refusal)
                            }
                            WorkingFolderReadError::Database(error) => {
                                DriverMethodReadError::Read(error)
                            }
                        })?;
                    if lead.binding.provider_name == provider {
                        let record = read_session_record(&snapshot, &id)?
                            .ok_or_else(|| session_not_found(&id))?;
                        current = Some((lead.binding, record));
                    }
                    (workspace.working_folder, workspace.place)
                } else if let Some(project_id) = request.project_id {
                    read_project_root_on(&snapshot, &project_id)?
                        .map_or_default(|root| (Some(root.canonical_root), root.place))
                } else {
                    (None, None)
                };
                let pinned = if session.is_none() {
                    if let Some(id) = &request.provider_account_id
                        && !query_registered_account(&snapshot, id)?
                            .is_some_and(|account| account.provider == provider)
                    {
                        return Err(DomainError::new(
                            "The provider account is not registered",
                            RefusalCode::ProviderAccountNotFound,
                        )
                        .into());
                    }
                    request.provider_account_id
                } else {
                    current
                        .as_ref()
                        .and_then(|(binding, _)| binding.provider_account_id.clone())
                };
                let account = match pinned {
                    Some(id) => CurrentProviderAccount::Current(id),
                    None => select_current_account(&snapshot, &provider)?,
                };
                snapshot.commit()?;
                Ok((account, folder, current))
            },
        )
        .await?;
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
    if reads_current_model && let Some((binding, _)) = &current {
        model_id = Some(binding.model_id.clone());
        larger_window = binding.larger_window;
    }
    let mut lead = driver
        .read_lead(LeadReadParams {
            place,
            provider_account_id,
            working_folder,
            model_id,
            larger_window,
            auto_compact_percent: knobs.auto_compact_percent,
        })
        .await?;
    if let Some(bound) = &lead.compaction {
        readings.record_provider_stops(
            request.provider,
            bound.bottom_stop_percent,
            bound.top_stop_percent,
        );
    }
    if let Some((binding, record)) = current {
        lead.permission_level = record.permission_level;
        lead.session_mode = record.session_mode;
        lead.waiting_changes = Some(record.waiting_changes);
        if reads_current_model {
            lead.model_id = binding.model_id;
            lead.effort = driver
                .observed_binding_for(&record.id)
                .effort
                .or(binding.effort)
                .or(lead.effort);
            lead.compaction = readings.compaction(&record.id).or(lead.compaction);
        }
    }
    Ok(lead)
}
