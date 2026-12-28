//! The daemon's approval side, built once beside the run engine: the approval service, the hold an
//! open ask puts on its run, the gate that lets go of a run's asks at its end, the permission check
//! every sensitive action passes, the provider asks, the rules the providers keep, the reviewer's
//! blocks and this machine's registrations. Its follows of the log begin once the start's recovery
//! pass has settled the runs.

use std::sync::{Arc, Weak};

use futures::FutureExt as _;
use futures::future::join_all;
use sidekicks_agent::tools::gate::gates_by_tool;
use sidekicks_approval::callback_tool_approvals::CallbackToolApprovals;
use sidekicks_approval::permission_asks::{PermissionAsks, PermissionAsksDeps};
use sidekicks_approval::permission_check::{PermissionCheck, PermissionCheckDeps};
use sidekicks_approval::reviewer_denials::ReviewerDenials;
use sidekicks_approval::rules::session_end::SessionRuleEnding;
use sidekicks_approval::rules::{ApprovalRules, ChangeProviderRules, ProviderRuleChange};
use sidekicks_approval::run_blocking::{ApprovalRunEnd, ApprovalRunHolds, RunHoldFollowing};
use sidekicks_approval::service::ApprovalService;
use sidekicks_approval::service::session_sweep::ApprovalSweep;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_policy::authorizer::Authorizer;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::registry::ProviderRegistry;
use sidekicks_provider::driver::session_control::{RevokeRuleParams, RuleFileChange};
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_provider::runtime_binding::store::read_binding;
use sidekicks_session::run::engine::RunEngine;
use sidekicks_session::run::read::read_run_provider;
use sidekicks_std::settle_all::settle_all;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::writer::DatabaseWriter;
use sidekicks_store::events::session::appender::SessionEventAppender;
use sidekicks_store::events::session::followers::{FollowerAttachment, SessionEventFollowers};
use sidekicks_store::machine::local::LocalMachine;
use sidekicks_store::machine::registry::MachineRegistry;
use sidekicks_workspace::git::process::GitRunner;
use sidekicks_workspace::git::worktree::watch::WorkingFolderWatcher;

use crate::daemon::process::stop::TaskStopFailure;

/// What the approval side is built from.
pub(crate) struct ApprovalStart {
    /// The daemon's one read pool.
    pub(crate) reads: Arc<DatabaseReadPool>,
    /// The daemon's one writer.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// The appender every approval event goes through.
    pub(crate) events: Arc<SessionEventAppender>,
    /// The working folders an answer marks stale.
    pub(crate) working_folders: Arc<WorkingFolderWatcher>,
    /// The registered drivers, which answer their providers' asks and keep their rules.
    pub(crate) providers: Arc<ProviderRegistry>,
    /// This machine, whose providers keep the rules made here and whose owner every check
    /// decides as.
    pub(crate) machine: LocalMachine,
    /// The one bound on shell-line reads.
    pub(crate) shell_lines: Arc<ShellLineReadingBound>,
    /// The current machine settings. Each new decision takes one snapshot.
    pub(crate) live_settings:
        tokio::sync::watch::Receiver<sidekicks_contracts::machine::settings::MachineSettings>,
    /// Every provider's background work, which the permission check refuses.
    pub(crate) background_work: Arc<BackgroundWorkForms>,
    /// Each live run's posture.
    pub(crate) postures: Arc<ExecutionPostureService>,
    /// The workflow actions' rules, loaded and checked at the start.
    pub(crate) authorizer: Arc<Authorizer>,
    /// The workspace port for looking up notes in the provider's execution place.
    pub(crate) git: GitRunner,
}

/// The approval side, each part built once and shared by `Arc`.
pub(crate) struct Approvals {
    /// Raises, answers and cancels approval cards.
    pub(crate) service: Arc<ApprovalService>,
    /// Holds each run with an open ask.
    pub(crate) run_holds: Arc<ApprovalRunHolds>,
    /// The setup gate that lets go of a run's asks at its end.
    pub(crate) run_end: Arc<ApprovalRunEnd>,
    /// Live permissions for commands waiting on a terminal lease.
    pub(crate) postures: Arc<ExecutionPostureService>,
    /// One approval check for callback tools and workflow steps.
    pub(crate) callbacks: Arc<CallbackToolApprovals>,
    /// The provider asks, the permission-ask port.
    pub(crate) asks: Arc<PermissionAsks>,
    /// The rules the providers keep, the session-rules port.
    pub(crate) rules: Arc<ApprovalRules>,
    /// The reviewer's blocks, the reviewer-denials port.
    pub(crate) denials: Arc<ReviewerDenials>,
    /// This machine's registrations and the owner they leave it.
    pub(crate) machines: Arc<MachineRegistry>,
}

// The original run's binding must be readable before editing its provider files.
#[derive(Debug, thiserror::Error)]
enum RuleProviderReadError {
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    #[error(transparent)]
    Database(#[from] rusqlite::Error),
}

/// The approval side's follows of the log, held for the stop.
pub(crate) struct ApprovalAttachments {
    // The reviewer's blocks' wakes, stopped first so no block waits on a stopped follow.
    denials: FollowerAttachment,
    sweep: ApprovalSweep,
    rule_ending: SessionRuleEnding,
    run_holds: RunHoldFollowing,
}

/// Builds the approval side over `deps`, its run holds reaching `engine`, which the run engine's
/// own build hands it before the engine exists.
pub(crate) fn build_approvals(engine: Weak<RunEngine>, deps: &ApprovalStart) -> Approvals {
    let run_holds = Arc::new(ApprovalRunHolds::new(engine, Arc::clone(&deps.reads)));
    let service = Arc::new(ApprovalService::new(
        Arc::clone(&deps.reads),
        Arc::clone(&deps.events),
        Arc::clone(&deps.writer),
        Arc::clone(&deps.working_folders),
        Arc::clone(&run_holds),
    ));
    let rules = Arc::new(ApprovalRules::new(
        Arc::clone(&deps.reads),
        Arc::clone(&deps.events),
        Arc::clone(&deps.writer),
        deps.machine.machine_id.clone(),
        change_provider_rules(Arc::clone(&deps.reads), Arc::clone(&deps.providers)),
        Arc::clone(&deps.shell_lines),
    ));
    let machines = Arc::new(MachineRegistry::new(
        Arc::clone(&deps.reads),
        Arc::clone(&deps.writer),
        deps.machine.clone(),
    ));
    let check = Arc::new(PermissionCheck::new(PermissionCheckDeps {
        reads: Arc::clone(&deps.reads),
        approvals: Arc::clone(&service),
        rules: Arc::clone(&rules),
        shell_lines: Arc::clone(&deps.shell_lines),
        live_settings: deps.live_settings.clone(),
        background_work: Arc::clone(&deps.background_work),
        postures: Arc::clone(&deps.postures),
        machine: Arc::clone(&machines),
        authorizer: Arc::clone(&deps.authorizer),
        git: deps.git.clone(),
    }));
    let asks = Arc::new(PermissionAsks::new(PermissionAsksDeps {
        reads: Arc::clone(&deps.reads),
        approvals: Arc::clone(&service),
        check: Arc::clone(&check),
        rules: Arc::clone(&rules),
        providers: Arc::clone(&deps.providers),
    }));
    let run_end = Arc::new(ApprovalRunEnd::new(Arc::clone(&service), Arc::clone(&asks)));
    let denials = Arc::new(ReviewerDenials::new(
        Arc::clone(&deps.reads),
        Arc::clone(&deps.events),
        Arc::clone(&deps.providers),
    ));
    Approvals {
        postures: Arc::clone(&deps.postures),
        service,
        run_holds,
        run_end,
        callbacks: Arc::new(CallbackToolApprovals::new(
            check,
            Arc::clone(&deps.providers),
            gates_by_tool()
                .into_iter()
                .chain(
                    crate::agent_tools::workflow::tools()
                        .map(|tool| (tool.description.name.to_owned(), tool.gate)),
                )
                .collect(),
        )),
        asks,
        rules,
        denials,
        machines,
    }
}

/// Starts the approval side's follows of `followers`: the closed sessions' sweep and rule ends,
/// the holds of each run that runs again with an ask open, and the reviewer's blocks' wakes. Called
/// once the start's recovery pass has settled the runs, inside the daemon's runtime.
pub(crate) fn start_approval_attachments(
    approvals: &Approvals,
    followers: &Arc<SessionEventFollowers>,
) -> ApprovalAttachments {
    ApprovalAttachments {
        denials: approvals.denials.start(followers),
        sweep: approvals.service.start(followers),
        rule_ending: approvals.rules.start(followers),
        run_holds: approvals.run_holds.start(followers),
    }
}

impl ApprovalAttachments {
    /// Stops every follow, the reviewer's blocks' first, and waits for the work under way; answers
    /// each follower whose task ended abnormally, every one having stopped.
    pub(crate) async fn stop(self, approvals: &Approvals) -> Vec<TaskStopFailure> {
        let Self {
            denials,
            sweep,
            rule_ending,
            run_holds,
        } = self;
        approvals.denials.stop(denials);
        let (sweep, rule_ending, run_holds) =
            tokio::join!(sweep.stop(), rule_ending.stop(), run_holds.stop());
        [
            ("approval sweep", sweep),
            ("session rules' end", rule_ending),
            ("approval run holds", run_holds),
        ]
        .into_iter()
        .filter_map(|(task, stopped)| stopped.err().map(|error| TaskStopFailure { task, error }))
        .collect()
    }
}

// A provider run's bindings all name the original driver. In contrast, the
// current lead need not own that file or be the only process holding a rule.
fn change_provider_rules(
    reads: Arc<DatabaseReadPool>,
    providers: Arc<ProviderRegistry>,
) -> ChangeProviderRules {
    Box::new(move |change| {
        let reads = Arc::clone(&reads);
        let providers = Arc::clone(&providers);
        async move {
            match change {
                ProviderRuleChange::Remove {
                    run_id,
                    session_id,
                    rule,
                    folders,
                    repeated_by,
                } => {
                    let (provider, account, shared) = reads
                        .read(
                            ReadLength::Short,
                            move |reader| -> Result<_, RuleProviderReadError> {
                                let snapshot = reader.unchecked_transaction()?;
                                let Some(owner) = read_run_provider(&snapshot, &run_id)? else {
                                    return Ok(None);
                                };
                                let shared = match repeated_by {
                                    Some(new_run) => {
                                        let Some(new) = read_run_provider(&snapshot, &new_run)?
                                        else {
                                            return Ok(None);
                                        };
                                        owner.provider == new.provider
                                    }
                                    None => false,
                                };
                                let binding = read_binding(&snapshot, &owner.binding_id)?;
                                snapshot.commit()?;
                                Ok(binding.map(|leg| {
                                    (owner.provider, leg.spawn_config.provider_account_id, shared)
                                }))
                            },
                        )
                        .await
                        .map_err(|error| DriverError::Internal(Box::new(error)))?
                        .ok_or_else(|| session_not_found(&session_id))?;
                    if shared {
                        return Ok(());
                    }
                    let driver = providers.lookup(&provider)?;
                    for project_folder in folders {
                        driver
                            .revoke_rule(RevokeRuleParams {
                                session_id,
                                provider_account_id: Some(account.clone()),
                                rule: rule.clone(),
                                file_change: RuleFileChange::Revoke,
                                project_folder,
                            })
                            .await?;
                    }
                    Ok(())
                }
                ProviderRuleChange::Refresh(params) => {
                    // Only a driver with a live process actually sends. A session
                    // without a current lead may still have a live peer.
                    let sends = providers
                        .drivers()
                        .map(|(_, driver)| driver.refresh_rules(params.clone()));
                    settle_all(join_all(sends).await, "applying session permissions")
                        .map(|_| ())
                        .map_err(|error| DriverError::Internal(Box::new(error)))
                }
            }
        }
        .boxed()
    })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use sidekicks_contracts::approval::{RememberedRuleSense, RememberedScopeKind};
    use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
    use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
    use sidekicks_policy::ask_rule::ProviderAskRule;
    use sidekicks_provider::driver::contract::MockProviderDriver;
    use sidekicks_provider::driver::contract::error::DriverError;
    use sidekicks_provider::driver::test_registry::{new_run_id, registry_of_first_provider};
    use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
    use sidekicks_store::database::writer::test_file::{TestDatabase, test_session_id};
    use sidekicks_store::events::log_service::test_fixture::open_log;

    use super::{ProviderRuleChange, change_provider_rules};
    use crate::daemon::schema::schema_parts;

    // Killed by mapping the read's refusal to an internal failure, which the person would read as
    // a fault instead of the session being gone.
    #[tokio::test]
    async fn a_file_revoke_without_its_original_run_is_refused_session_not_found() {
        let database = TestDatabase::new(schema_parts());
        let _log = open_log(&database, None).await;
        let change = change_provider_rules(
            Arc::new(DatabaseReadPool::new(database.path(), 8)),
            Arc::new(registry_of_first_provider(Arc::new(
                MockProviderDriver::new(),
            ))),
        );

        let revoked = change(ProviderRuleChange::Remove {
            run_id: new_run_id(),
            repeated_by: None,
            session_id: test_session_id(),
            rule: ProviderAskRule {
                command_patterns: Vec::new(),
                kind: RememberedScopeKind::Project,
                sense: RememberedRuleSense::Allow,
                action: ToolCallActionKind::Command,
                subject: "git status".to_owned(),
            },
            folders: vec!["/repos/app".into()],
        })
        .await;

        assert!(
            matches!(
                &revoked,
                Err(DriverError::Refused(refusal)) if refusal.code == RefusalCode::SessionNotFound
            ),
            "{revoked:?}"
        );
    }
}
