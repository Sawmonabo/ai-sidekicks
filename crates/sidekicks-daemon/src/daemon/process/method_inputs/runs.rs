//! Run methods share the queue that delivers interventions and continues paused runs.

use std::sync::Arc;

use crate::daemon::artifact_methods::ArtifactMethods;
use crate::daemon::process::database::DatabaseFile;
use crate::daemon::process::session_services::SessionServices;
use crate::ipc::handlers::agent::command::CommandMethodSources;
use crate::ipc::handlers::approval::ApprovalMethodSources;
use crate::ipc::handlers::run::control::RunControlServices;
use crate::ipc::handlers::run::queue::RunQueueMethods;
use crate::ipc::handlers::run::recovery::RunRecovery;
use crate::orchestration::session_messages::SessionMessageService;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::port::run_pause::ContinuedMessages;
use sidekicks_session::agent_tree::controls::ChildRunControls;
use sidekicks_session::interventions::service::InterventionService;

/// Services for run control, approvals, commands and queued messages.
pub(crate) struct RunMethods {
    /// The approval methods' sources.
    pub(crate) approvals: Arc<ApprovalMethodSources>,
    /// The run control methods' services.
    pub(crate) controls: RunControlServices,
    /// A person's controls on one helper of a run.
    pub(crate) children: Arc<ChildRunControls>,
    /// The command methods' sources.
    pub(crate) commands: Arc<CommandMethodSources>,
    /// The run queue methods' inputs.
    pub(crate) queue: RunQueueMethods,
}

impl RunMethods {
    /// Shares a single delivery handle across the lead and child controls.
    pub(super) fn new(
        session: &SessionServices,
        database: &DatabaseFile,
        registry: &Arc<ProviderRegistry>,
        session_messages: &Arc<SessionMessageService>,
        artifacts: &ArtifactMethods,
        recovery: RunRecovery,
    ) -> Self {
        let continued: Arc<dyn ContinuedMessages> = Arc::new(session.queue.delivery());
        Self {
            approvals: Arc::new(ApprovalMethodSources {
                pool: Arc::clone(&database.pool),
                permission_asks: Arc::clone(&session.approvals.asks),
                rules: Arc::clone(&session.approvals.rules),
                reviewer_denials: Arc::clone(&session.approvals.denials),
                queue: Arc::clone(&session.queue),
            }),
            controls: RunControlServices {
                messages: Arc::clone(session_messages),
                queue: Arc::clone(&session.queue),
                recovery: Arc::new(recovery),
                interventions: Arc::clone(&session.interventions),
                pauses: Arc::clone(&session.pauses),
                choices: Arc::clone(&session.choices),
                continued: Arc::clone(&continued),
            },
            children: Arc::new(ChildRunControls::new(
                Arc::clone(&database.pool),
                Arc::clone(registry),
                InterventionService::clone(&session.interventions),
                Arc::clone(&session.pauses),
                continued,
                Arc::clone(&session.appender),
                Arc::clone(&database.read_damaged_from_sequence),
            )),
            commands: Arc::new(CommandMethodSources {
                pool: Arc::clone(&database.pool),
                running: Arc::clone(&session.running_commands),
                providers: Arc::clone(registry),
                read_damaged_from_sequence: Arc::clone(&database.read_damaged_from_sequence),
            }),
            queue: RunQueueMethods {
                messages: Arc::clone(session_messages),
                queue: Arc::clone(&session.queue),
                log: Arc::clone(&database.event_log),
                pool: Arc::clone(&database.pool),
                signals: Arc::clone(&session.signals),
                read_damaged_from_sequence: Arc::clone(&database.read_damaged_from_sequence),
                attachments: Arc::clone(&artifacts.attachments) as _,
            },
        }
    }
}
