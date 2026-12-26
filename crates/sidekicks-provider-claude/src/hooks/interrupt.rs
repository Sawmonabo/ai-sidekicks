//! Which interrupts Claude Code reports itself, learned from this process's startup listing.

use std::sync::{Arc, Weak};

use serde::Deserialize;
use serde_json::{Value, json};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::controls::events::{
    ProviderWarningSource, SessionNotice, SessionNoticePostedPayload,
};
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::port::agent_hook::{
    AgentHookPort, AgentHookRequest, AgentHookTools, matching_handlers,
};
use sidekicks_provider::run::delivery::InboundDelivery;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::capability_probe::UNSUPPORTED_SUBTYPE_PREFIX;
use crate::delivery::stream::ClaudeSessionStream;
use crate::run::routes::ClaudeRunRoute;
use crate::run::start::ClaudeRunStart;
use crate::session::errors::ClaudeSessionError;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::slots::ClaudeInterruptSlot;
use crate::session::state::LiveClaudeSession;
use crate::session::transport::control::ClaudeControlRequest;
use crate::session::transport::inbound::ClaudeControlAnswer;

#[derive(Clone, Copy, PartialEq)]
enum InterruptEvent {
    Native,
    Absent,
    Unread,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Listing {
    event_catalog: Vec<Event>,
}

#[derive(Deserialize)]
struct Event {
    name: String,
}

/// The process's own event catalog and the runner for interrupts it cannot report.
pub(crate) struct ClaudeInterruptHooks {
    catalog: watch::Sender<Option<InterruptEvent>>,
    runner: AgentHookPort,
}

/// The interrupt's original actor and grants, captured before the first control wait.
pub(crate) struct ClaudeInterrupt {
    request: AgentHookRequest,
    catalog: Option<watch::Receiver<Option<InterruptEvent>>>,
    runner: AgentHookPort,
    account: ClaudeProcessAccount,
    slot: ClaudeInterruptSlot,
    helper_event: Option<Weak<()>>,
    helper_stream: Option<Arc<ClaudeSessionStream>>,
}

impl ClaudeInterruptHooks {
    /// A new process always reads its own catalog, including on relaunch.
    pub(crate) fn new(runner: AgentHookPort) -> Self {
        Self {
            catalog: watch::Sender::new(None),
            runner,
        }
    }

    /// Select the actual run before asking the provider to stop. A missing route cannot
    /// become a runless interrupt, which belongs only to a failed provider turn opening.
    pub(crate) fn capture(
        &self,
        start: &ClaudeRunStart,
        live: &Arc<LiveClaudeSession>,
        run_id: Option<RunId>,
    ) -> Option<ClaudeInterrupt> {
        let (provider_account_id, admission) = live.account.admission()?;
        let legs = &live.spawn_bound_legs;
        if provider_account_id != legs.payer.id {
            return None;
        }
        let slot = start.slots.observe_interrupt(live)?;
        let session = live.session_id;
        let route = match run_id {
            Some(run) => Some(start.routes.route_of(run)?),
            None => None,
        };
        let (binding_id, helper) = match &route {
            Some(ClaudeRunRoute::Lead {
                session_id,
                binding_id,
            }) if *session_id == session => (Some(binding_id.clone()), None),
            Some(ClaudeRunRoute::Child(route))
                if route.session_id == session && !route.is_refused =>
            {
                (Some(route.binding_id.clone()), Some(route))
            }
            Some(_) => return None,
            None => (None, None),
        };
        let mut input = json!({
            "session_id": live.provider_session_id, "cwd": legs.working_directory,
            "hook_event_name":"Interrupt", "source":"user", "reason":"stop", "via":"client"
        });
        let mut model = None;
        let mut helper_tools = None;
        let hooks = match helper {
            None => legs
                .agent_settings
                .as_ref()
                .and_then(|settings| settings.hooks.as_ref()),
            Some(route) => {
                let role = route.role.as_deref()?;
                let definition = legs.subagent_policy.as_ref().and_then(|policy| {
                    policy
                        .definitions()
                        .iter()
                        .find(|definition| definition.name == role)
                });
                input["agent_id"] = Value::from(route.agent_id.as_str());
                input["agent_type"] = Value::from(role);
                helper_tools = definition.and_then(|definition| definition.tools.as_deref());
                model = definition
                    .and_then(|definition| definition.model.as_ref())
                    .map(|model| model.as_str().to_owned());
                definition.and_then(|definition| definition.hooks.as_ref())
            }
        };
        let hooks = hooks?;
        let Value::Object(input) = input else {
            unreachable!()
        };
        let handlers = match matching_handlers(hooks, "Interrupt", &input) {
            Ok(handlers) if handlers.is_empty() => return None,
            Ok(handlers) => handlers,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not match a Claude Code interrupt hook"
                );
                return None;
            }
        };
        let mut helper_stream = None;
        let mut helper_event = None;
        if let Some(route) = helper {
            let run = run_id?;
            if !start
                .routes
                .controls_child(run, session, route.agent_id.as_str())
            {
                return None;
            }
            let original = start.streams.get(session)?;
            if !original.account().admission()?.1.ptr_eq(&admission) {
                return None;
            }
            let (event, selected) = original.helper_interrupt(route.agent_id.as_str(), run)?;
            if let Some(selected) = selected {
                model = Some(selected.as_str().to_owned());
            }
            helper_event = Some(event);
            helper_stream = Some(original);
        }
        let request = AgentHookRequest {
            session_id: live.session_id,
            run_id,
            binding_id,
            expanded_arguments: None,
            tools: AgentHookTools::capture(&handlers, helper_tools, |name| {
                let grant = live.tool_servers.as_ref()?.connection(name)?;
                Some(Arc::downgrade(&grant))
            }),
            provider: crate::DESCRIPTOR.provider_id(),
            provider_account_id,
            is_current: Arc::new(move |_| admission.strong_count() != 0),
            model: model.unwrap_or_else(|| lock(&live.settings).running_model.clone()),
            working_folder: legs.working_directory.clone(),
            command_environment: crate::spawn::environment::without_interrupted_turn_resume(
                legs.spawn_environment.clone(),
            )
            .into(),
            handlers,
            input,
            cancel: CancellationToken::new(),
        };
        Some(ClaudeInterrupt {
            request,
            catalog: helper.is_none().then(|| self.catalog.subscribe()),
            runner: self.runner.clone(),
            account: live.account.clone(),
            slot,
            helper_event,
            helper_stream,
        })
    }
}

impl ClaudeInterrupt {
    /// Start handlers outside the stop's deadline. Helpers and an immediate
    /// process close never get Claude Code's own event.
    pub(crate) fn notify(self, is_closing: bool) {
        let Self {
            mut request,
            catalog,
            runner,
            account,
            slot,
            helper_event,
            helper_stream,
        } = self;
        let account_current = request.is_current;
        request.is_current = Arc::new(move |id| {
            slot.is_current(is_closing)
                && helper_event
                    .as_ref()
                    .is_none_or(|event| event.strong_count() != 0)
                && account_current(id)
        });
        // A closing interrupt intentionally outlives its process. Keep its account
        // observation alive without retaining a grant through an account change.
        let closing = is_closing.then_some((account, helper_stream));
        tokio::spawn(async move {
            let _closing = closing;
            if !is_closing && let Some(mut catalog) = catalog {
                let event = catalog
                    .wait_for(Option::is_some)
                    .await
                    .ok()
                    .and_then(|answer| *answer);
                if event != Some(InterruptEvent::Absent) {
                    return;
                }
            }
            if request.check_authority().is_err() {
                return;
            }
            match runner.require_port() {
                Err(error) => tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "could not reach the interrupt hook runner"
                ),
                Ok(runner) => {
                    if let Err(error) = runner.fire(request).await {
                        tracing::warn!(
                            error = &error as &(dyn std::error::Error + 'static),
                            "a Claude Code interrupt hook failed"
                        );
                    }
                }
            }
        });
    }
}

fn read_event(answer: &Result<ClaudeControlAnswer, ClaudeSessionError>) -> Option<InterruptEvent> {
    match answer {
        Err(ClaudeSessionError::ControlRequestRefused { provider_error, .. })
            if provider_error.starts_with(UNSUPPORTED_SUBTYPE_PREFIX) =>
        {
            Some(InterruptEvent::Absent)
        }
        Err(_) => None,
        Ok(answer) => {
            let listing =
                serde_json::from_str::<Listing>(answer.response.as_deref()?.get()).ok()?;
            Some(
                if listing
                    .event_catalog
                    .iter()
                    .any(|event| event.name == "Interrupt")
                {
                    InterruptEvent::Native
                } else {
                    InterruptEvent::Absent
                },
            )
        }
    }
}

/// Shares the inspector's startup request. A failed read gets one retry and never authorizes a
/// second interrupt handler where Claude Code might already have fired the first.
pub(crate) async fn read_catalog(
    live: &LiveClaudeSession,
    sources: &ClaudeSpawnSources,
) -> Result<ClaudeControlAnswer, ClaudeSessionError> {
    let listing = || {
        live.channel
            .send_control_request(ClaudeControlRequest::GetHooksListing {})
    };
    let mut answer = listing().await;
    let event = if let Some(event) = read_event(&answer) {
        event
    } else {
        answer = listing().await;
        read_event(&answer).unwrap_or(InterruptEvent::Unread)
    };
    live.interrupt_hooks.catalog.send_replace(Some(event));
    if event == InterruptEvent::Unread {
        let session_id = live.session_id;
        tracing::warn!(%session_id,"could not read Claude Code's hook event catalog after retry");
        let notice=SessionNoticePostedPayload::Notice(SessionNotice::ProviderWarning{
            session_id, source: ProviderWarningSource::Warning,
            text:Some(FreeFormText::new("Could not read Claude Code’s hook events after two attempts. Claude Code will handle its own interrupt hooks.".to_owned()).expect("a fixed warning fits")),
            details:None
        });
        if let Some(dispatch) = sources.ports.inbound_dispatch.port()
            && let Err(error) = dispatch
                .dispatch(InboundDelivery::SessionNotice { session_id, notice })
                .await
        {
            tracing::warn!(%session_id, error = &error as &(dyn std::error::Error + 'static), "could not post the hook catalog warning");
        }
    }
    answer
}
