//! A recap belongs to one resting lead, turn and login. Callers supply focus and their
//! subscription cursor, never a model, an account or any part of the prompt.

use std::collections::VecDeque;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::FutureExt as _;
use sidekicks_contracts::provider::account::record::{CredentialGeneration, ProviderAccountId};
use sidekicks_contracts::provider::driver::capabilities::find_provider_model_row;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::session::event_cursor::{decode_event_cursor, encode_event_cursor};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionRecap;
use sidekicks_contracts::session::recap::{
    SessionRecapRequest, SessionRecapResponse, SessionRecapText,
};
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::registry::{
    HandlerContext, HandlerError, MethodRegistryBuilder, RegistrationError,
};
use sidekicks_provider::driver::SessionSpawnContextResolver;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::generation::{
    AutoRecapPolicy, GenerationReply, GenerationRequest, GenerationTarget, PassAdmission, RecapText,
};
use sidekicks_provider::driver::contract::params_and_results::ListModelsParams;
use sidekicks_provider::driver::ports::resolve_run_folder;
use sidekicks_provider::driver::session_control::SessionAccountPin;
use sidekicks_provider::driver::session_inspector::InspectedSession;
use sidekicks_provider::runtime_binding::store::mint_runtime_binding_id;
use sidekicks_queue::provider_session::account_starts::SessionAccountStarts;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::events::session::ownership;
use tokio_util::sync::CancellationToken;

use self::history::Selection;
use crate::ipc::handlers::driver::{DriverMethodReadError, DriverMethodSources};
use crate::orchestration::budget_accountant::BudgetAccountant;

mod history;

type Folders = PortRegistration<Arc<dyn SessionSpawnContextResolver>>;

struct Recaps {
    sources: Arc<DriverMethodSources>,
    accounts: Arc<dyn SessionAccountStarts>,
    budget: Arc<BudgetAccountant>,
    folders: Arc<Folders>,
    requests: KeyedLock<SessionId>,
    recent: Mutex<VecDeque<Attempt>>,
}

/// Register one automatic recap service shared by every local window.
pub(crate) fn register(
    builder: &mut MethodRegistryBuilder,
    sources: &Arc<DriverMethodSources>,
    accounts: &Arc<dyn SessionAccountStarts>,
    budget: Arc<BudgetAccountant>,
    folders: &Arc<Folders>,
) -> Result<(), RegistrationError> {
    let recaps = Arc::new(Recaps {
        sources: Arc::clone(sources),
        accounts: Arc::clone(accounts),
        budget,
        folders: Arc::clone(folders),
        requests: KeyedLock::new(),
        recent: Mutex::default(),
    });
    builder.register::<SessionRecap, _>(move |request, context: HandlerContext| {
        let service = Arc::clone(&recaps);
        async move {
            if context.origin.local_device().is_none() || context.hook_origin.is_some() {
                return Ok(SessionRecapResponse::default());
            }
            let cancel = context.cancellation.child_token();
            let _on_drop = cancel.clone().drop_guard();
            let result = service.check(request, &cancel).await?;
            Ok(result.unwrap_or_default())
        }
        .boxed()
    })
}

#[derive(Clone, PartialEq, Eq)]
struct Revision {
    session: SessionId,
    lead: i64,
    binding: RuntimeBindingId,
    account: ProviderAccountId,
    generation: CredentialGeneration,
    turn: i64,
}

struct Attempt {
    revision: Revision,
    answer: Option<SessionRecapText>,
    retry_at: Option<i64>,
}

impl Attempt {
    fn response(&self, now: i64) -> SessionRecapResponse {
        SessionRecapResponse {
            recap: self.answer.clone(),
            check_after_ms: self.retry_at.and_then(|at| remaining(at, now)),
        }
    }
}

fn remaining(at: i64, now: i64) -> Option<SafeInt<1>> {
    SafeInt::new(at.saturating_sub(now).try_into().ok()?)
}

fn deadline(start: i64, delay: Duration) -> i64 {
    start.saturating_add(i64::try_from(delay.as_millis()).unwrap_or(i64::MAX))
}

impl Recaps {
    async fn check(
        &self,
        request: SessionRecapRequest,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionRecapResponse>, HandlerError> {
        let session = request.session_id;
        let (Ok(cursor), Some(away)) = (
            decode_event_cursor(&request.cursor),
            request.away_since.unix_millisecond(),
        ) else {
            return Ok(None);
        };
        let _request = cancel
            .run_until_cancelled(self.requests.acquire(session))
            .await
            .ok_or(HandlerError::Canceled)?;
        let Some(selection) = self.selection(session, cursor).await? else {
            return Ok(None);
        };
        let Ok(driver) = self.sources.providers.lookup(&selection.payer.provider) else {
            return Ok(None);
        };
        let Some(policy) = driver.auto_recap() else {
            return Ok(None);
        };
        if selection.completed.len() < policy.completed_turns {
            return Ok(None);
        }
        let Some(now) = WireInstant::now().unix_millisecond() else {
            return Ok(None);
        };
        if away > now {
            return Ok(None);
        }
        let start = if policy.delay_after_blur {
            selection.ended_at.max(away)
        } else {
            selection.ended_at
        };
        if let Some(delay) = remaining(deadline(start, policy.delay), now) {
            return Ok(Some(SessionRecapResponse {
                recap: None,
                check_after_ms: Some(delay),
            }));
        }
        let revision = Revision {
            session,
            lead: selection.revision,
            binding: selection.leg.id.clone(),
            account: selection.payer.account_id.clone(),
            generation: selection.payer.credential_generation,
            turn: selection.completed[0],
        };
        let Some(_owner) =
            ownership::admit::<DriverMethodReadError>(&self.sources.pool, session).await?
        else {
            return Ok(None);
        };
        let Ok(Some(_login)) = cancel
            .run_until_cancelled(self.accounts.hold_account_free(revision.account.clone()))
            .await
            .ok_or(HandlerError::Canceled)?
        else {
            return Ok(None);
        };
        let eligible = self.eligible(session, driver.as_ref(), &selection);
        if !cancel
            .run_until_cancelled(eligible)
            .await
            .ok_or(HandlerError::Canceled)?
            || !self.current(session, cursor, &selection).await?
        {
            return Ok(None);
        }
        let retry = {
            let recent = lock(&self.recent);
            let previous = recent.iter().find(|item| item.revision.session == session);
            if let Some(previous) = previous {
                if previous.revision == revision {
                    if previous.retry_at.is_none_or(|at| at > now) {
                        return Ok(Some(previous.response(now)));
                    }
                } else if selection
                    .completed
                    .iter()
                    .take(policy.additional_turns)
                    .any(|turn| *turn <= previous.revision.turn)
                {
                    return Ok(None);
                }
            }
            previous.is_some_and(|item| item.revision == revision)
        };
        if self.budget.is_at_spend_limit(session).await?.is_some() {
            return Ok(None);
        }
        let prepare = self.prepare(session, &selection, driver.as_ref(), policy);
        let Some((target, prompt)) = cancel
            .run_until_cancelled(prepare)
            .await
            .ok_or(HandlerError::Canceled)??
        else {
            return Ok(None);
        };
        let check = async {
            if cancel.is_cancelled()
                || self.budget.is_at_spend_limit(session).await?.is_some()
                || !self.current(session, cursor, &selection).await?
                || cancel.is_cancelled()
            {
                return Ok::<_, HandlerError>(false);
            }
            // Once a paid pass is authorized it must not be replayed on cancellation.
            self.remember(Attempt {
                revision: revision.clone(),
                answer: None,
                retry_at: None,
            });
            Ok(true)
        };
        let reply = PassAdmission::run(pin!(check), |admission| {
            driver.generate_text(GenerationRequest {
                target,
                admission,
                prompt,
                output_schema: policy.output_schema(),
                cancel: cancel.clone(),
            })
        })
        .await?;
        if cancel.is_cancelled() {
            return Err(HandlerError::Canceled);
        }
        let Some(reply) = reply else { return Ok(None) };
        if !self.current(session, cursor, &selection).await? {
            return Ok(None);
        }
        let now = WireInstant::now().unix_millisecond().unwrap_or(now);
        let (answer, retry_at) = match reply {
            Ok(GenerationReply::Answer(text)) => (
                policy
                    .parse(&text)
                    .and_then(|text| to_wire(text, revision.turn)),
                None,
            ),
            Err(_) if !retry => (None, policy.retry_delay.map(|delay| deadline(now, delay))),
            Ok(GenerationReply::Refused(_)) | Err(_) => (None, None),
        };
        let attempt = Attempt {
            revision,
            answer,
            retry_at,
        };
        let result = attempt.response(now);
        self.remember(attempt);
        Ok(Some(result))
    }

    // Only the most recent answer per session. No transcript, prompt or credential is retained.
    fn remember(&self, attempt: Attempt) {
        let mut recent = lock(&self.recent);
        recent.retain(|old| old.revision.session != attempt.revision.session);
        recent.push_front(attempt);
        recent.truncate(128);
    }

    async fn selection(
        &self,
        session: SessionId,
        cursor: i64,
    ) -> Result<Option<Selection>, HandlerError> {
        if (self.sources.read_damaged_from_sequence)(&session).is_some() {
            return Ok(None);
        }
        let providers = Arc::clone(&self.sources.providers);
        let selected = self
            .sources
            .pool
            .read(
                ReadLength::Short,
                move |reader| -> Result<_, DriverMethodReadError> {
                    let db = reader.unchecked_transaction()?;
                    Ok(Selection::read(&db, &providers, session, cursor)?)
                },
            )
            .await?;
        Ok(selected.filter(|selection| {
            selection.lead.binding.provider_account_id.is_some()
                || self
                    .accounts
                    .pending_move(session.into(), &selection.payer.provider)
                    .is_none()
        }))
    }

    async fn current(
        &self,
        session: SessionId,
        cursor: i64,
        expected: &Selection,
    ) -> Result<bool, HandlerError> {
        let _read = self
            .accounts
            .provider_locks()
            .read(expected.payer.provider.clone())
            .await;
        Ok(self.selection(session, cursor).await?.is_some_and(|next| {
            next.revision == expected.revision
                && next.lead == expected.lead
                && next.leg == expected.leg
                && next.payer.same_payer_as(&expected.payer)
                && next.completed == expected.completed
        }))
    }

    async fn eligible(
        &self,
        session: SessionId,
        driver: &dyn ProviderDriver,
        selection: &Selection,
    ) -> bool {
        let Ok(Some(working_folder)) = resolve_run_folder(&self.folders, session).await else {
            return false;
        };
        let inspected = InspectedSession {
            session_id: session,
            provider_account_id: selection.payer.account_id.clone(),
            account_pin: SessionAccountPin::for_binding(
                selection.lead.binding.provider_account_id.as_ref(),
            ),
            runtime_metadata: Some(selection.leg.runtime_metadata.clone()),
            working_folder,
            auto_memory: None,
        };
        driver
            .auto_recap_enabled(inspected, selection.leg.run_id)
            .await
            .unwrap_or(false)
    }

    async fn prepare(
        &self,
        session: SessionId,
        selection: &Selection,
        driver: &dyn ProviderDriver,
        policy: AutoRecapPolicy,
    ) -> Result<Option<(GenerationTarget, String)>, HandlerError> {
        let account = selection.payer.account_id.clone();
        let Ok(models) = driver
            .list_models(ListModelsParams {
                independent_agent: None,
                session_id: Some(session),
                provider_account_id: Some(account.clone()),
            })
            .await
        else {
            return Ok(None);
        };
        let binding = &selection.lead.binding;
        let Some(model) = find_provider_model_row(
            &models,
            binding.model_id.as_str(),
            binding.larger_window.is_some(),
        ) else {
            return Ok(None);
        };
        let target = GenerationTarget {
            session_id: session,
            account,
            model: model.clone(),
            binding_id: mint_runtime_binding_id(),
        };
        let history = selection.excerpts();
        let words = self
            .sources
            .pool
            .read(
                ReadLength::Long,
                move |reader| -> Result<_, DriverMethodReadError> {
                    Ok(history.read(reader, session, policy.history_max_bytes())?)
                },
            )
            .await?;
        Ok(words.map(|words| (target, policy.prompt(&words))))
    }
}

fn to_wire(text: RecapText, turn: i64) -> Option<SessionRecapText> {
    Some(SessionRecapText {
        turn_cursor: encode_event_cursor(turn).ok()?,
        summary: FreeFormText::new(text.summary).ok()?,
        next_action: text.next_action.map(FreeFormText::new).transpose().ok()?,
    })
}
