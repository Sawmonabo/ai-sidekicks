//! What each Codex service's events do through the session pieces: a process's end ends the turns
//! of the sessions on it, a service back resumes their conversations, a crash loop tells them it
//! stays down, a failed start tells the queue their processes are gone, a rate-limit push is filed
//! and a terminal service's planned restart moves them, as an account service's restart in place,
//! after its executor ended or a sign-in beside it finished, resumes them, and a retired service's
//! kept state is dropped. The service marks holds and releases in event order. The driver's
//! tasks post notices and recover the conversations.

use std::sync::Arc;

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::run::control::ProcessExit;

use crate::lifecycle::CodexDriverParts;
use crate::lifecycle::effects::CodexDriverLink;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;
use crate::service::supervisor::events::{CodexServiceEvents, CodexServiceRecoveryCause};
use crate::session::errors::CodexError;
use crate::session::recovery::build_move::CodexServiceRestart;

/// The service events of every service the driver dials, acted on through the composed pieces.
pub(crate) struct CodexDriverServiceEvents {
    link: Arc<CodexDriverLink>,
}

impl CodexDriverServiceEvents {
    /// Events reaching the pieces through `link`.
    pub(crate) fn new(link: Arc<CodexDriverLink>) -> Self {
        Self { link }
    }

    // Runs `act` on the driver's tasks; before any session composed the pieces, no session is on
    // the service, so the event has nothing to act on.
    fn spawn<Act, Acting>(&self, service: &Arc<CodexService>, event: &'static str, act: Act)
    where
        Act: FnOnce(Arc<CodexDriverParts>, Arc<CodexService>) -> Acting,
        Acting: Future<Output = ()> + Send + 'static,
    {
        let Some(parts) = self.link.parts() else {
            log_event_before_any_session(service, event);
            return;
        };
        let tasks = parts.tasks.clone();
        tasks.spawn(act(parts, Arc::clone(service)));
    }
}

impl CodexServiceEvents for CodexDriverServiceEvents {
    fn process_exited(&self, service: &Arc<CodexService>, exit: Option<&ProcessExit>) {
        let exit = exit.cloned();
        // Remembered here, in the service's own event order, so a restart's recovery spawned
        // earlier cannot forget an exit that came after it, and the exit's turn ends marked begun,
        // which the next restart's notice waits for.
        if let Some(parts) = self.link.parts() {
            if let Some(exit) = &exit {
                parts.recovery.remember_exit(service, exit.clone());
            }
            parts.voice_calls.service_closed(service, &parts.tasks);
            parts
                .tasks
                .spawn(parts.recovery.end_turns_on_exit(service, exit));
        } else {
            log_event_before_any_session(service, "process exited");
        }
    }

    fn recovered(&self, service: &Arc<CodexService>, cause: CodexServiceRecoveryCause) {
        let Some(parts) = self.link.parts() else {
            log_event_before_any_session(service, "recovered");
            return;
        };
        // Marked here, in the service's own event order, before the service reads as up.
        let ended = parts.recovery.take_exit(service);
        let generation = parts.recovery.owe_resumes(service);
        let agents = crate::session::recovery::in_place_resume::resume_agents(service, generation);
        let tasks = parts.tasks.clone();
        let service = Arc::clone(service);
        tasks.spawn(async move {
            tokio::join!(
                parts.recovery.recover(&service, cause, generation, ended),
                agents
            );
        });
    }

    fn crash_loop(&self, service: &Arc<CodexService>, start_failure: Option<Arc<CodexError>>) {
        let Some(parts) = self.link.parts() else {
            log_event_before_any_session(service, "crash loop");
            return;
        };
        // Set the hold in the same event order as recovered. Only posting
        // the notices can wait for a task to run.
        let notice = parts.recovery.report_sessions_gone(service, true);
        let tasks = parts.tasks.clone();
        let service = Arc::clone(service);
        tasks.spawn(async move {
            parts
                .recovery
                .crash_loop(&service, notice, start_failure.as_deref())
                .await;
        });
    }

    fn start_failed(&self, service: &Arc<CodexService>) {
        if let Some(parts) = self.link.parts() {
            parts.recovery.report_sessions_gone(service, false);
        } else {
            log_event_before_any_session(service, "start failed");
        }
    }

    fn rate_limits_observed(&self, service: &Arc<CodexService>) {
        self.spawn(
            service,
            "rate limits observed",
            |parts, service| async move {
                parts.rate_limits.file(&service, None).await;
            },
        );
    }

    fn planned_restart_requested(&self, service: &Arc<CodexService>) {
        let Some(parts) = self.link.parts() else {
            if service.kind() == CodexServiceKind::Account {
                service.request_home_change(true);
            } else {
                log_event_before_any_session(service, "planned restart");
            }
            return;
        };
        parts
            .recovery
            .request_restart(service, CodexServiceRestart::Beside(None));
    }

    fn restart_in_place_requested(&self, service: &Arc<CodexService>) {
        match self.link.parts() {
            Some(parts) => parts
                .recovery
                .request_restart(service, CodexServiceRestart::InPlace),
            // Before any session composed the pieces no session is on the service, so its own
            // planned restart, which resumes nothing, brings the new process up.
            None => service.request_planned_restart(),
        }
    }

    // Called on the retiring task itself, so the exit kept for a service no recovery reads again
    // is dropped as the service goes.
    fn retired(&self, service: &Arc<CodexService>) {
        if let Some(relay) = service.exec_relay() {
            let cleanup = relay.forget_commands(None);
            service.dependencies().exec_relay.tasks.spawn(async move {
                if let Err(error) = cleanup.await {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "could not remove a retired Codex service's command channel"
                    );
                }
            });
        }
        if let Some(parts) = self.link.parts() {
            parts.voice_calls.service_closed(service, &parts.tasks);
            parts.recovery.forget_retired(service);
            parts
                .tasks
                .spawn(parts.release.forget_service(service.id()));
        }
    }
}

// Logs a service event that came before any session composed the pieces.
fn log_event_before_any_session(service: &CodexService, event: &'static str) {
    tracing::debug!(
        provider_account_id = service
            .provider_account_id()
            .as_ref()
            .map(ProviderAccountId::as_str),
        event,
        "a codex service event came before any session, with nothing to act on"
    );
}
