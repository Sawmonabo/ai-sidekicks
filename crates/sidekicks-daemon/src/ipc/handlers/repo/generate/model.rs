//! Keep the exact listed model variant for the whole request. Prices only
//! decide the automatic choice. They never determine how large a prompt the provider takes.

use std::pin::pin;
use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::agent::definition::binding::AgentProviderBinding;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::CommitTextModel;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::find_provider_model_row;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::account::resolver::{
    current_registered_account, registered_provider_account,
};
use sidekicks_provider::account::sign_in::InFlightGuard;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::generation::{
    GenerationLimits, GenerationReply, GenerationRequest, GenerationTarget, PassAdmission,
};
use sidekicks_provider::driver::contract::params_and_results::ListModelsParams;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_session::run::stored_leg::read_lead_binding_on;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::read::session_read_bound;
use sidekicks_workspace::working_folder::{
    SessionWorkingFolder, WorkingFolderReadError, read_working_folder,
};
use tokio_util::sync::CancellationToken;

use super::super::diff::ProjectOwner;
use super::{Generate, failed, generation_error};
use crate::ipc::handlers::driver::DriverMethodReadError;

/// The provider, exact model and window chosen once, with the last verified catalog.
pub(super) struct Model<'a> {
    selection: Selection<'a>,
    owner: ProjectOwner,
    catalog: Catalog,
}

struct Selection<'a> {
    generate: &'a Generate,
    session: SessionId,
    provider: ProviderId,
    driver: Arc<dyn ProviderDriver>,
    pin: Option<ProviderAccountId>,
}

struct Catalog {
    payer: RegisteredAccount,
    target: GenerationTarget,
    limits: GenerationLimits,
}

impl Generate {
    /// Resolve the folder and lead together before reading any changes.
    pub(super) async fn snapshot(
        &self,
        session_id: SessionId,
    ) -> Result<(SessionWorkingFolder, AgentProviderBinding), HandlerError> {
        let bound = session_read_bound(
            self.sources.read_damaged_from_sequence.as_ref(),
            &session_id,
            None,
        );
        Ok(self
            .sources
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, DriverMethodReadError> {
                    let snapshot = reader.unchecked_transaction()?;
                    let binding = read_session_lead(&snapshot, &session_id, bound)?
                        .ok_or_else(|| session_not_found(&session_id))?
                        .binding;
                    let folder =
                        read_working_folder(&snapshot, &session_id).map_err(
                            |error| match error {
                                WorkingFolderReadError::Refused(refusal) => {
                                    DriverMethodReadError::Refused(refusal)
                                }
                                WorkingFolderReadError::Database(error) => {
                                    DriverMethodReadError::Read(error)
                                }
                            },
                        )?;
                    Ok((folder, binding))
                },
            )
            .await?)
    }

    /// Ignore a stale catalog, including a failure on a replaced login.
    pub(super) async fn model(
        &self,
        session: SessionId,
        lead: &AgentProviderBinding,
        choice: Option<&CommitTextModel>,
        owner: ProjectOwner,
    ) -> Result<Model<'_>, HandlerError> {
        let provider = choice.map_or(&lead.provider_name, |choice| &choice.provider);
        let driver =
            self.sources.providers.lookup(provider).map_err(|error| {
                DomainError::new(error.message, RefusalCode::ProviderNotInstalled)
            })?;
        let selection = Selection {
            generate: self,
            session,
            provider: provider.clone(),
            driver,
            pin: lead
                .provider_account_id
                .clone()
                .filter(|_| provider == &lead.provider_name),
        };
        let (id, large) = choice.map_or((&lead.model_id, lead.larger_window.is_some()), |choice| {
            (&choice.model_id, choice.larger_window)
        });
        loop {
            let (payer, _credentials) = selection.hold().await?;
            let listed = selection
                .catalog(&payer, id.as_str(), large, choice.is_none())
                .await;
            if selection.current(&payer).await? {
                return Ok(Model {
                    selection,
                    owner,
                    catalog: listed?,
                });
            }
        }
    }
}

impl Selection<'_> {
    fn pending_move(&self) -> Option<tokio::sync::watch::Receiver<()>> {
        if self.pin.is_some() {
            return None;
        }
        self.generate
            .accounts
            .pending_move(self.session.into(), &self.provider)
    }

    // A provider releases its lock on acceptance. The previous binding may remain
    // visible until this particular session moves or is handed back.
    async fn payer(&self) -> Result<Option<RegisteredAccount>, HandlerError> {
        let session = self.session;
        let provider = self.provider.clone();
        let pin = self.pin.clone();
        let sources = &self.generate.sources;
        let _read = self
            .generate
            .accounts
            .provider_locks()
            .read(provider.clone())
            .await;
        if self.pending_move().is_some() {
            return Ok(None);
        }
        let bound = session_read_bound(&*sources.read_damaged_from_sequence, &session, None);
        sources
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, DriverMethodReadError> {
                    let snapshot = reader.unchecked_transaction()?;
                    let lead = read_lead_binding_on(&snapshot, &session, bound, None, true)?
                        .ok_or_else(|| session_not_found(&session))?;
                    let account = pin.as_ref().or_else(|| {
                        lead.payer()
                            .filter(|_| lead.lead.binding.provider_name == provider)
                    });
                    Ok(match account {
                        Some(id) => registered_provider_account(&snapshot, &provider, id),
                        None => current_registered_account(&snapshot, &provider),
                    })
                },
            )
            .await?
            .map(Some)
            .map_err(generation_error)
    }

    // Never wait for a move while holding credentials or a prepared provider process.
    async fn current(&self, payer: &RegisteredAccount) -> Result<bool, HandlerError> {
        Ok(self
            .payer()
            .await?
            .is_some_and(|next| payer.same_payer_as(&next)))
    }

    async fn hold(&self) -> Result<(RegisteredAccount, Arc<InFlightGuard>), HandlerError> {
        loop {
            // Closure can also mean replacement. Always check again before reading.
            while let Some(mut pending) = self.pending_move() {
                let _settled = pending.changed().await;
            }
            let Some(payer) = self.payer().await? else {
                continue;
            };
            let held = self
                .generate
                .accounts
                .hold_account_free(payer.account_id.clone())
                .await;
            if self.current(&payer).await? {
                return Ok((payer, held?.ok_or(HandlerError::Canceled)?));
            }
        }
    }

    async fn catalog(
        &self,
        payer: &RegisteredAccount,
        id: &str,
        large: bool,
        automatic: bool,
    ) -> Result<Catalog, HandlerError> {
        let account = payer.account_id.clone();
        let session_id = self.session;
        let models = self
            .driver
            .list_models(ListModelsParams {
                independent_agent: None,
                // The session chooses the installation even for another provider's account.
                session_id: Some(session_id),
                provider_account_id: Some(account.clone()),
            })
            .await
            .map_err(generation_error)?;
        let priced = if automatic && let Some(prices) = self.generate.sources.price_list.port() {
            let ids: Vec<_> = models
                .iter()
                .map(|model| model.native_id().as_str())
                .collect();
            prices.mark_in_use(&ids).await;
            prices
                .table()
                .lowest_price(&models, |model| model.native_id().as_str())
        } else {
            None
        };
        let model = priced
            .or_else(|| find_provider_model_row(&models, id, large))
            .ok_or_else(|| {
                failed(&format!(
                    "The selected model {id} is unavailable on this account."
                ))
            })?;
        let target = GenerationTarget {
            session_id,
            account,
            model: model.clone(),
            // Generation starts its own process, possibly before the lead has ever run.
            binding_id: mint_runtime_binding_id(),
        };
        let limits = self
            .driver
            .generation_limits(target.clone())
            .await
            .map_err(generation_error)?;
        Ok(Catalog {
            payer: payer.clone(),
            target,
            limits,
        })
    }
}

impl Model<'_> {
    /// Limits used to size every batch in this comparison.
    pub(super) fn limits(&self) -> &GenerationLimits {
        &self.catalog.limits
    }

    /// Dispatch only after the selected login and checkout still own the prepared pass.
    pub(super) async fn generate(
        &mut self,
        prompt: &str,
        schema: &Map<String, Value>,
        cancel: &CancellationToken,
    ) -> Result<GenerationReply, HandlerError> {
        loop {
            let _credentials = cancel
                .run_until_cancelled(self.prepare())
                .await
                .ok_or(HandlerError::Canceled)??;
            // Both cancellation and admission can await this same checkout read.
            // Keep a single copy of its state across the provider setup.
            let check = async {
                cancel
                    .run_until_cancelled(pin!(self.admit()))
                    .await
                    .ok_or(HandlerError::Canceled)?
            };
            let reply = PassAdmission::run(pin!(check), |admission| {
                self.selection.driver.generate_text(GenerationRequest {
                    target: self.catalog.target.clone(),
                    admission,
                    prompt: prompt.to_owned(),
                    output_schema: schema.clone(),
                    cancel: cancel.clone(),
                })
            })
            .await?;
            if let Some(reply) = reply {
                return reply.map_err(generation_error);
            }
        }
    }

    /// Keep completed notes. Only unsubmitted work may be prepared on a new login.
    async fn prepare(&mut self) -> Result<Arc<InFlightGuard>, HandlerError> {
        loop {
            let (payer, held) = self.selection.hold().await?;
            if !payer.same_payer_as(&self.catalog.payer) {
                let model = &self.catalog.target.model;
                let listed = self
                    .selection
                    .catalog(
                        &payer,
                        model.native_id().as_str(),
                        model.larger_window,
                        false,
                    )
                    .await;
                if !self.selection.current(&payer).await? {
                    continue;
                }
                let next = listed?;
                if next.target.model.native_id() != model.native_id()
                    || next.limits.window != self.catalog.limits.window
                {
                    return Err(failed(
                        "The selected model or window is unavailable on this account.",
                    )
                    .into());
                }
                self.catalog = next;
            }
            return Ok(held);
        }
    }

    /// Recheck the original checkout and account after provider setup.
    async fn admit(&self) -> Result<bool, HandlerError> {
        self.selection
            .generate
            .review
            .require_checkout(self.selection.session, &self.owner)
            .await
            .map_err(super::comparison::comparison_error)?;
        self.selection.current(&self.catalog.payer).await
    }
}
