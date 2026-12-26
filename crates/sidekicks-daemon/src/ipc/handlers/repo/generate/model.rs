//! Pin one account and the exact listed model variant for the whole request. Prices only
//! decide the automatic choice. They never determine how large a prompt the provider takes.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::CommitTextModel;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::{ProviderModel, find_provider_model_row};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::resolver::select_current_account;
use sidekicks_provider::driver::CurrentProviderAccount;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::generation::{GenerationLimits, GenerationTarget};
use sidekicks_provider::driver::contract::params_and_results::ListModelsParams;
use sidekicks_provider::pricing::list::{PriceTable, RateBase};
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};

use crate::ipc::handlers::driver::DriverMethodReadError;

use super::super::diff::{ProjectOwner, Review};
use super::{Generate, failed, generation_error};

/// The single provider and model serving every pass.
pub(super) struct Model {
    pub(super) review: Arc<Review>,
    pub(super) owner: ProjectOwner,
    pub(super) target: GenerationTarget,
    pub(super) limits: GenerationLimits,
    pub(super) driver: Arc<dyn ProviderDriver>,
}

impl Generate {
    /// Resolve the folder, lead and account under one snapshot before reading any changes.
    pub(super) async fn snapshot(
        &self,
        session_id: SessionId,
        choice: Option<&CommitTextModel>,
    ) -> Result<
        (
            SessionWorkingFolder,
            AgentProviderBinding,
            ProviderAccountId,
        ),
        HandlerError,
    > {
        let bound = session_read_bound(
            self.sources.read_damaged_from_sequence.as_ref(),
            &session_id,
            None,
        );
        let picked = choice.map(|choice| choice.provider.clone());
        let (folder, binding, account) =
            self.sources
                .pool
                .read(
                    ReadLength::Short,
                    move |reader| -> Result<_, DriverMethodReadError> {
                        let snapshot = reader.unchecked_transaction()?;
                        let binding = read_session_lead(&snapshot, &session_id, bound)?
                            .ok_or_else(|| session_not_found(&session_id))?
                            .binding;
                        let folder = read_working_folder(&snapshot, &session_id).map_err(
                            |error| match error {
                                WorkingFolderReadError::Refused(refusal) => {
                                    DriverMethodReadError::Refused(refusal)
                                }
                                WorkingFolderReadError::Database(error) => {
                                    DriverMethodReadError::Read(error)
                                }
                            },
                        )?;
                        let provider = picked.as_ref().unwrap_or(&binding.provider_name);
                        let account = match &binding.provider_account_id {
                            Some(account) if provider == &binding.provider_name => {
                                CurrentProviderAccount::Current(account.clone())
                            }
                            _ => select_current_account(&snapshot, provider)?,
                        };
                        snapshot.commit()?;
                        Ok((folder, binding, account))
                    },
                )
                .await?;
        Ok((
            folder,
            binding,
            account.into_required().map_err(generation_error)?,
        ))
    }

    /// List on the pinned account, including a chosen provider other than the lead's.
    pub(super) async fn model(
        &self,
        session_id: SessionId,
        lead: &AgentProviderBinding,
        choice: Option<&CommitTextModel>,
        account: ProviderAccountId,
        owner: ProjectOwner,
    ) -> Result<Model, HandlerError> {
        let provider = choice.map_or(&lead.provider_name, |choice| &choice.provider);
        let driver =
            self.sources.providers.lookup(provider).map_err(|error| {
                DomainError::new(error.message, RefusalCode::ProviderNotInstalled)
            })?;
        let models = driver
            .list_models(ListModelsParams {
                independent_agent: None,
                // The session chooses the installation even for another provider's account.
                session_id: Some(session_id),
                provider_account_id: Some(account.clone()),
            })
            .await
            .map_err(generation_error)?;
        let priced = if choice.is_none()
            && let Some(prices) = self.sources.price_list.port()
        {
            let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
            prices.mark_in_use(&ids).await;
            lowest_price(&models, &prices.table())
        } else {
            None
        };
        let (id, large) = choice.map_or((&lead.model_id, lead.larger_window.is_some()), |choice| {
            (&choice.model_id, choice.larger_window)
        });
        let model = priced
            .or_else(|| find_provider_model_row(&models, id.as_str(), large))
            .ok_or_else(|| {
                failed(&format!(
                    "The selected model {} is unavailable on this account.",
                    id.as_str()
                ))
            })?;
        let target = GenerationTarget {
            session_id,
            account,
            model: model.clone(),
            // Generation starts its own process, possibly before the lead has ever run.
            binding_id: mint_runtime_binding_id(),
        };
        let limits = driver
            .generation_limits(target.clone())
            .await
            .map_err(generation_error)?;
        Ok(Model {
            review: Arc::clone(&self.review),
            owner,
            target,
            limits,
            driver,
        })
    }
}

fn lowest_price<'a>(models: &'a [ProviderModel], prices: &PriceTable) -> Option<&'a ProviderModel> {
    models
        .iter()
        .filter_map(|model| {
            let row = prices.row(model.id.as_str())?;
            let input = row.rate(RateBase::Input, None, None, None)?;
            let output = row.rate(RateBase::Output, None, None, None);
            Some(((input, output.is_none(), output), model))
        })
        .min_by(|(left, _), (right, _)| left.cmp(right))
        .map(|(_, model)| model)
}
