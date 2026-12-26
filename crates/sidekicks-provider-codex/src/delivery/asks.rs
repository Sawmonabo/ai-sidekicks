//! Codex's approvals and questions: each is first a permission ask the run engine attributes to its
//! run's execution, then, once admitted, the approvals' or the questions card's to answer, held at
//! the connection meanwhile; the session's queue never waits for the person. Until that owner is
//! registered the ask stays pending at Codex; nothing answers it in its place.
//!
//! An exact command can be kept for the session. A project grant answers this call once and
//! writes the proposed prefix only in the project's own rule files. Prefixes covering destructive
//! Git stay with the daemon. Corrections and decline reasons reach the same turn by a steer.
//! Codex keeps one pending question per turn, so a second question on a turn takes the first's
//! card back.

use std::collections::HashMap;
use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex};

use futures::FutureExt as _;
use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::approval::{ApprovalRequestId, RememberedScopeKind};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::question::QuestionClose;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::background_work::BackgroundWorkForms;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::{
    ProviderRequestAnswer, RespondToRequestParams,
};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::mcp::elicitation_form::is_supported_elicitation;
use sidekicks_provider::port::permission_ask::{
    CommandRuleOffer, McpToolAsk, McpToolDecision, PermissionAskPort, ProviderAskAction,
    ProviderPermissionAnswer, ProviderPermissionAsk, ProviderPermissionAskWithdrawal,
    ProviderRuleNotKeptError,
};
use sidekicks_provider::port::question::{QuestionPort, QuestionReply};
use sidekicks_provider::project_rule_folders::write_into_project_folders;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::run::delivery::{
    DeliveryBinding, DeliveryOperation, InboundDelivery, InboundOutcome,
};
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use tokio_util::task::TaskTracker;

use self::attribution::HeldCard;
use self::decision::{codex_approval_tool, compose_codex_answer, compose_correction_key};
use crate::attachments::compose_codex_text_input;
use crate::delivery::ask_action::read_codex_ask_action;
use crate::delivery::asks::questions::observe_answer;
use crate::delivery::frames::CodexFrameDelivery;
use crate::hooks::agents::AgentHookTarget;
use crate::rules::file_holds::{CodexRuleFileHold, hold_codex_project_rule_files};
use crate::rules::{CodexProjectRuleWrite, CodexRulesError};
use crate::run::steer::steer_codex_run;
use crate::server_requests::{
    CodexAnswerSent, CodexAskKind, CodexAskOwner, CodexInboundServerRequest, CodexRoutedMethod,
    CodexServerRequestAnswer, CodexServerRequestDecision,
};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::inbound::CodexSessionInboundSender;
use crate::session::state::{CodexSessionRecord, CodexSteerContent};
use crate::transport::diagnostics::{CodexDeliveryPort, CodexTransportDiagnostic};

pub(crate) mod attribution;
mod decision;
pub(crate) mod questions;

/// The two owners an admitted ask goes to, each registered at runtime.
pub(crate) struct CodexAskOwners {
    /// The approval pipeline's intake.
    pub(crate) permission_asks: Arc<PortRegistration<Arc<dyn PermissionAskPort>>>,
    /// The questions card's intake.
    pub(crate) questions: Arc<PortRegistration<Arc<dyn QuestionPort>>>,
}

/// Keep the grant in every folder, restoring earlier files if a later write fails.
pub(crate) async fn save_project_rule(
    project_rules: &Arc<dyn CodexProjectRules>,
    codex_home: &Path,
    login: crate::rules::RuleLogin,
    project_folders: &[std::path::PathBuf],
    rule: &ProviderAskRule,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    let holds = hold_codex_project_rule_files(project_folders).await?;
    write_into_project_folders(
        project_folders,
        rule,
        |project_folder, rule| {
            let project_rules = Arc::clone(project_rules);
            let codex_home = codex_home.to_owned();
            let hold = holds
                .hold_project_rule_file(project_folder)
                .for_login(&login);
            async move {
                project_rules
                    .write(&codex_home, project_folder, rule, &hold)
                    .await
            }
            .boxed()
        },
        |project_folder, _rule, change| {
            let project_rules = Arc::clone(project_rules);
            let hold = holds.hold_project_rule_file(project_folder);
            async move { project_rules.take_back(change, &hold).await }.boxed()
        },
        Vec::new(),
    )
    .await?;
    Ok(())
}

/// Writes a project's rule into one of the project's working folders, or takes back what it wrote.
pub(crate) trait CodexProjectRules: Send + Sync {
    /// Writes `rule` into `project_folder`'s own rule file, the file `hold` holds, answering what
    /// the write changed. Fails as the write fails, as Codex would refuse the rule, and where
    /// the project's `.codex` folder is `codex_home`, the session's.
    fn write<'call>(
        &'call self,
        codex_home: &'call Path,
        project_folder: &'call Path,
        rule: &'call ProviderAskRule,
        hold: &'call CodexRuleFileHold,
    ) -> BoxFuture<'call, Result<CodexProjectRuleWrite, CodexRulesError>>;

    /// Puts the project rule file `hold` holds since the write back as it was before `write` made
    /// `change`, so a rule the write replaced stands again, leaving every other rule file as it
    /// is. Fails as the file cannot be written or deleted.
    fn take_back<'call>(
        &'call self,
        change: &'call CodexProjectRuleWrite,
        hold: &'call CodexRuleFileHold,
    ) -> BoxFuture<'call, Result<(), CodexRulesError>>;
}

/// What the hand-off delivers through, reads with and writes a project's rules with.
pub(crate) struct CodexAskHandOffDependencies {
    /// The frame delivery, through which each ask reaches the run engine.
    pub(crate) delivery: Arc<CodexFrameDelivery>,
    /// The owners an admitted ask goes to.
    pub(crate) owners: CodexAskOwners,
    /// The daemon-wide bound a command ask's line is read under.
    pub(crate) shell_lines: Arc<ShellLineReadingBound>,
    /// Every provider's background work, which no command ask may start.
    pub(crate) background_work: Arc<BackgroundWorkForms>,
    /// How a project rule is written into one working folder.
    pub(crate) project_rules: Arc<dyn CodexProjectRules>,
    /// The driver's tasks, which its shutdown waits for; each card is raised and taken back on
    /// one.
    pub(crate) tasks: TaskTracker,
}

/// An approval held for its card: the turn it holds, the run it is on, and what it would do.
struct CodexHeldApproval {
    mcp_tool: Option<McpToolAsk>,
    turn_id: Option<String>,
    run_id: RunId,
    action: ProviderAskAction,
    /// The scopes a rule on it may take, handed to its card.
    rule_scopes: Vec<RememberedScopeKind>,
    command_rule: Option<CommandRuleOffer>,
}

/// What the hand-off remembers per session, never held across an await.
#[derive(Default)]
struct CodexAskState {
    /// The approvals held for their card, by session then delivery key.
    held_approvals: HashMap<SessionId, HashMap<String, HeldCard<CodexHeldApproval>>>,
    /// The corrected commands and paths approved, by session then turn, each with the card it was
    /// approved on, taken by Codex's next ask for it in the same turn and dropped when the turn
    /// ends.
    corrections: HashMap<SessionId, HashMap<String, HashMap<String, ApprovalRequestId>>>,
    /// The questions held for their card, by session then delivery key.
    pending_questions: HashMap<SessionId, HashMap<String, HeldCard<Option<String>>>>,
}

/// Hands Codex's approvals and questions to the run engine, then to their owner, and carries the
/// answers back.
pub(crate) struct CodexAskHandOff {
    dependencies: CodexAskHandOffDependencies,
    state: Arc<Mutex<CodexAskState>>,
}

impl CodexAskHandOff {
    /// The hand-off over `dependencies`.
    pub(crate) fn new(dependencies: CodexAskHandOffDependencies) -> Self {
        Self {
            dependencies,
            state: Arc::new(Mutex::new(CodexAskState::default())),
        }
    }

    /// Delivers one approval or question of `record`'s session as a permission ask on `owner`'s
    /// binding and, once the run engine admits it, holds it for its card, the card raised once the
    /// connection holds the ask. An ask on no run, one the run engine absorbed or refused, and a
    /// command that would start a provider's background work are refused at Codex, and an
    /// unsupported tool server request is declined. Called on the session's task; it never waits
    /// for the person.
    pub(crate) async fn hold(
        &self,
        record: &CodexSessionRecord,
        owner: Option<CodexAskOwner>,
        request: &CodexInboundServerRequest,
    ) -> CodexServerRequestDecision {
        let method = request.method.method();
        let Some(owner) = owner else {
            return refuse(format!(
                "The provider's \"{method}\" request belongs to no run this daemon holds, so no \
                 one can answer it."
            ));
        };
        let mut params = match read_params(request) {
            Ok(params) => params,
            Err(reason) => return refuse(reason),
        };
        let thread = read_non_empty_string(&params, "threadId");
        let target = AgentHookTarget::for_ask(record, thread, &owner);
        let proxy = if request.method == CodexRoutedMethod::ElicitationRequest {
            record.mcp_proxy_for_thread(thread)
        } else {
            None
        };
        if let Some(proxy) = proxy {
            proxy.restore_server(&mut params, "serverName");
        }
        let on_sent = observe_answer(target.as_ref(), request, &params);
        // An unsupported server request raises no card and is declined.
        if request.ask_kind == CodexAskKind::Question
            && request.method == CodexRoutedMethod::ElicitationRequest
            && !is_supported_elicitation(&Value::Object(params.clone()))
        {
            return CodexServerRequestDecision::Answer {
                answer: CodexServerRequestAnswer::Replied {
                    reply: QuestionReply::Close(QuestionClose::Declined),
                },
                on_sent,
            };
        }
        let approval = match request.ask_kind {
            CodexAskKind::Approval => {
                match self
                    .read_approval(record, owner.run_id, request, &params, proxy)
                    .await
                {
                    Ok(approval) => Some(approval),
                    Err(refused) => return refused,
                }
            }
            CodexAskKind::Question | CodexAskKind::CallbackTool => None,
        };
        let delivery = InboundDelivery::PermissionAsk {
            binding: DeliveryBinding {
                binding_id: owner.binding_id.clone(),
                operation: Some(DeliveryOperation {
                    correlation_key: &request.request_id,
                    is_opening: true,
                }),
            },
        };
        let outcome = self
            .dependencies
            .delivery
            .send(record, delivery, method)
            .await;
        if outcome != Some(InboundOutcome::AskAdmitted) {
            return refuse(format!(
                "The provider's \"{method}\" request belongs to a run that already ended or was \
                 cut, so it is not asked."
            ));
        }
        match approval {
            Some(approval) => {
                self.hand_approval(record, request, params, approval, target, on_sent)
            }
            None => self.hand_question(record, owner.run_id, request, &params, on_sent),
        }
    }

    /// Delivers the answer before any follow-up text or project rule. Reports
    /// steering errors separately. Returns a delivery error or
    /// [`ProviderRuleNotKeptError`] when the answer landed but saving the rule failed.
    pub(crate) async fn answer(
        &self,
        service: &CodexService,
        inbound: &CodexSessionInboundSender,
        session_id: SessionId,
        params: RespondToRequestParams,
    ) -> Result<(), DriverError> {
        let connection = service.connection()?;
        let admitted = {
            let state = lock(&self.state);
            match &params.response {
                ProviderRequestAnswer::Permission(_) => state
                    .held_approvals
                    .get(&session_id)
                    .and_then(|held| held.get(&params.request_id))
                    .is_some_and(|held| held.accepts(params.run_id, &connection)),
                ProviderRequestAnswer::Question(_) => state
                    .pending_questions
                    .get(&session_id)
                    .and_then(|held| held.get(&params.request_id))
                    .is_some_and(|held| held.accepts(params.run_id, &connection)),
            }
        };
        if !admitted {
            return Err(CodexError::Transport {
                detail: "This run no longer holds the Codex request.".to_owned(),
                cause: None,
            }
            .into());
        }
        let answer = match params.response {
            ProviderRequestAnswer::Question(reply) => {
                connection
                    .answer_held_request(
                        &params.request_id,
                        &CodexServerRequestAnswer::Replied { reply },
                    )
                    .await?;
                lock(&self.state).forget_question(session_id, &params.request_id);
                return Ok(());
            }
            ProviderRequestAnswer::Permission(answer) => answer,
        };
        connection
            .answer_held_request(&params.request_id, &compose_codex_answer(&answer))
            .await?;
        if let Some(held) = self.take_held(session_id, &params.request_id)
            && let Some(turn_id) = held.details.turn_id.clone()
            && let Some(steer) = self.compose_steer_after(session_id, &held.details, &answer)
            && let Err(error) =
                steer_after_answer(inbound, held.details.run_id, turn_id.clone(), steer).await
        {
            // The decision already reached Codex. A missing follow-up cannot
            // reopen the decision or leave a correction for a later command.
            if let ProviderPermissionAnswer::Allow {
                correction: Some(correction),
                ..
            } = &answer
                && let Some(corrections) = lock(&self.state)
                    .corrections
                    .get_mut(&session_id)
                    .and_then(|turns| turns.get_mut(&turn_id))
            {
                corrections.retain(|_, id| *id != correction.approval_request_id);
            }
            report_owner_failure(
                Some(held.account.clone()),
                CodexDeliveryPort::PermissionAsk,
                session_id,
                Box::new(error),
            );
        }
        let made_rule = match &answer {
            ProviderPermissionAnswer::Allow { made_rule, .. }
            | ProviderPermissionAnswer::Refuse { made_rule, .. } => made_rule.as_ref(),
        };
        if let Some(made_rule) = made_rule
            && made_rule.rule.kind == RememberedScopeKind::Project
        {
            let rule_not_kept = |source: Box<dyn Error + Send + Sync>| {
                DriverError::RuleNotKept(ProviderRuleNotKeptError { source })
            };
            service
                .check_personal_home()
                .map_err(|error| rule_not_kept(Box::new(error)))?;
            if let Some(guest) = &service.dependencies().guest {
                crate::rules::settings::ProjectEdit::Grant {
                    project_folders: made_rule.project_folders.clone(),
                    rule: made_rule.rule.clone(),
                }
                .send(&service, guest)
                .await
                .map_err(|error| rule_not_kept(Box::new(error)))?;
            } else {
                save_project_rule(
                    &self.dependencies.project_rules,
                    &service.home().codex_home,
                    crate::rules::RuleLogin::selected(&service),
                    &made_rule.project_folders,
                    &made_rule.rule,
                )
                .await
                .map_err(rule_not_kept)?;
            }
        }
        Ok(())
    }

    /// Settles the card of an ask Codex resolved itself, or whose turn ended, before anyone
    /// answered it: an approval's on the approvals, a question's on the questions card. A failed
    /// withdrawal is reported under the session's `provider_account_id`.
    pub(crate) fn withdraw(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        request_id: &str,
        ask_kind: CodexAskKind,
    ) {
        match ask_kind {
            CodexAskKind::Approval => {
                if let Some(held) = self.take_held(session_id, request_id) {
                    held.let_go.cancel();
                }
                self.withdraw_approval_card(session_id, provider_account_id, request_id.to_owned());
            }
            CodexAskKind::Question => {
                lock(&self.state).forget_question(session_id, request_id);
                self.withdraw_question_card(session_id, provider_account_id, request_id.to_owned());
            }
            CodexAskKind::CallbackTool => {}
        }
    }

    /// Forgets the approvals a closed session held, the corrections it waited on and its pending
    /// questions, each one's take told it was let go.
    pub(crate) fn forget_session(&self, session_id: SessionId) {
        lock(&self.state).corrections.remove(&session_id);
        self.release_cards(session_id);
    }

    /// Retire deliveries on a closing or replaced connection. The provider can redeliver
    /// a pending question on resume under a fresh key.
    pub(crate) fn release_cards(&self, session_id: SessionId) {
        let (approvals, questions) = {
            let mut state = lock(&self.state);
            (
                state.held_approvals.remove(&session_id),
                state.pending_questions.remove(&session_id),
            )
        };
        for (key, approval) in approvals.into_iter().flatten() {
            approval.let_go.cancel();
            self.withdraw_approval_card(session_id, approval.account.clone(), key);
        }
        for (key, question) in questions.into_iter().flatten() {
            question.let_go.cancel();
            self.withdraw_question_card(session_id, question.account.clone(), key);
        }
    }

    /// Drops the corrections an ended turn's asks could have carried out, which no later turn may,
    /// and the questions it had pending, which Codex let go of with it, each one's take told so.
    pub(crate) fn forget_turn_asks(&self, session_id: SessionId, turn_id: &str) {
        let mut state = lock(&self.state);
        remove_nested(&mut state.corrections, session_id, turn_id);
        let Some(pending) = state.pending_questions.get_mut(&session_id) else {
            return;
        };
        pending.retain(|_, question| {
            let is_of_turn = question.details.as_deref() == Some(turn_id);
            if is_of_turn {
                question.let_go.cancel();
            }
            !is_of_turn
        });
        if pending.is_empty() {
            state.pending_questions.remove(&session_id);
        }
    }

    // Reads what an approval would do and the card a corrected command or path carries out; a
    // command that would start a provider's background work is refused here.
    async fn read_approval(
        &self,
        record: &CodexSessionRecord,
        run_id: RunId,
        request: &CodexInboundServerRequest,
        params: &Map<String, Value>,
        proxy: Option<&crate::mcp::proxy::CodexProxy>,
    ) -> Result<CodexHeldApproval, CodexServerRequestDecision> {
        let changed_paths = read_non_empty_string(params, "itemId")
            .and_then(|item_id| record.delivery.changed_paths_by_item_id.get(item_id))
            .cloned()
            .unwrap_or_default();
        let line_length = read_non_empty_string(params, "command").map_or(0, str::len);
        let method = request.method.method();
        let read_params = params.clone();
        let background_work = Arc::clone(&self.dependencies.background_work);
        let line_shells = Arc::clone(&self.dependencies.delivery.dependencies.line_shells);
        let mcp_tool = proxy.and_then(|proxy| proxy.elicited_tool(params));
        let (mut reading, mcp_tool) = self
            .dependencies
            .shell_lines
            .read(line_length, move |reader| {
                let reading = read_codex_ask_action(
                    method,
                    &read_params,
                    &changed_paths,
                    mcp_tool.as_ref(),
                    &background_work,
                    &line_shells,
                    reader,
                );
                (reading, mcp_tool)
            })
            .await
            .expect("a shell-line read never panics, and a panic ends the daemon");
        if let Some(refusal) = reading.command_refusal {
            return Err(refuse(refusal.to_owned()));
        }
        let turn_id = read_non_empty_string(params, "turnId");
        if let ProviderAskAction::Tool { tool_name } = &mut reading.action
            && let Some(tool) = mcp_tool.as_ref()
            && let Some(turn) = turn_id
            && let Some(exact) = proxy.and_then(|proxy| proxy.hook_spelling(turn, tool))
        {
            *tool_name = exact;
        }
        Ok(CodexHeldApproval {
            mcp_tool,
            turn_id: turn_id.map(str::to_owned),
            run_id,
            action: reading.action,
            rule_scopes: reading.rule_scopes,
            command_rule: reading.command_rule,
        })
    }

    // Holds an approval for the approval pipeline, naming the card an ask for a command or path a
    // person corrected and approved carries out, so the permission check answers it with no card.
    fn hand_approval(
        &self,
        record: &CodexSessionRecord,
        request: &CodexInboundServerRequest,
        params: Map<String, Value>,
        mut approval: CodexHeldApproval,
        target: Option<AgentHookTarget>,
        on_sent: Option<CodexAnswerSent>,
    ) -> CodexServerRequestDecision {
        let session_id = record.session_id;
        let correction_key = compose_correction_key(&approval.action);
        let correction_of = {
            let mut state = lock(&self.state);
            let corrections = approval
                .turn_id
                .as_deref()
                .and_then(|turn_id| state.corrections.get_mut(&session_id)?.get_mut(turn_id));
            correction_key
                .as_deref()
                .zip(corrections)
                .and_then(|(key, corrections)| corrections.remove(key))
        };
        let mcp_tool = approval.mcp_tool.take();
        let action = approval.action.clone();
        let rule_scopes = std::mem::take(&mut approval.rule_scopes);
        let command_rule = approval.command_rule.take();
        let run_id = approval.run_id;
        let Some(held) = HeldCard::hold(record, request, run_id, approval) else {
            return refuse("Codex withdrew this approval.".to_owned());
        };
        let let_go = held.let_go.clone();
        let connection = held.connection.clone();
        let state = Arc::clone(&self.state);
        lock(&self.state)
            .held_approvals
            .entry(session_id)
            .or_default()
            .insert(request.request_id.clone(), held);
        let Some(port) = self.dependencies.owners.permission_asks.port().cloned() else {
            return CodexServerRequestDecision::Held {
                on_held: None,
                on_sent,
            };
        };
        let tool_name = codex_approval_tool(request.method)
            .map(str::to_owned)
            .or_else(|| match &action {
                ProviderAskAction::Tool { tool_name } => Some(tool_name.clone()),
                _ => None,
            })
            .unwrap_or_else(|| request.method.method().to_owned());
        let prompt = read_non_empty_string(&params, "reason")
            .or_else(|| read_non_empty_string(&params, "message"))
            .map(str::to_owned);
        let tool_call_id = read_non_empty_string(&params, "itemId").map(str::to_owned);
        let ask = ProviderPermissionAsk {
            agent_notes: None,
            // Codex still asked after applying its native mode, or supplied no identity.
            is_provider_flagged: request.method == CodexRoutedMethod::ElicitationRequest
                && mcp_tool
                    .as_ref()
                    .is_none_or(|tool| tool.decision() == McpToolDecision::Allow),
            mcp_tool,
            session_id,
            run_id,
            request_id: request.request_id.clone(),
            tool_name,
            input: Value::Object(params),
            action,
            rule_scopes,
            command_rule,
            is_asked_by_rule: false,
            tool_call_id,
            prompt,
            correction_of,
        };
        let provider_account_id = record.provider_account_id.clone();
        let tasks = self.dependencies.tasks.clone();
        // Raised once the connection holds the ask, since an answer the daemon reaches at once
        // must find it held.
        let take_ask = move || {
            tasks.spawn(async move {
                if let_go.is_cancelled() {
                    return;
                }
                if let Some(hook) = target {
                    hook.notify(
                        "Notification",
                        serde_json::json!({
                            "notification_type": "permission_prompt",
                            "message": ask.prompt,
                            "tool_name": ask.tool_name,
                        }),
                    );
                }
                let request_id = ask.request_id.clone();
                if let Err(error) = port.take_ask(ask).await {
                    report_owner_failure(
                        Some(provider_account_id.clone()),
                        CodexDeliveryPort::PermissionAsk,
                        session_id,
                        error,
                    );
                    // A rule-save error can arrive after Codex has received the answer.
                    // Only the original dial can prove this exact delivery still needs one.
                    if !let_go.is_cancelled()
                        && let Some(connection) = connection.upgrade()
                        && connection.holds_request(&request_id)
                    {
                        let refusal = CodexServerRequestAnswer::Refuse {
                            reason: "The approval could not be shown.".to_owned(),
                        };
                        let sent = connection.answer_final_request(&request_id, &refusal).await;
                        if let Err(error) = sent {
                            report_owner_failure(
                                Some(provider_account_id.clone()),
                                CodexDeliveryPort::PermissionAsk,
                                session_id,
                                Box::new(error),
                            );
                        } else {
                            remove_nested(
                                &mut lock(&state).held_approvals,
                                session_id,
                                &request_id,
                            );
                            let_go.cancel();
                        }
                    }
                }
                // Withdrawal can win while the approval owner waits for rules or recovery.
                if let_go.is_cancelled()
                    && let Err(error) = port
                        .withdraw_ask(ProviderPermissionAskWithdrawal {
                            session_id,
                            request_id,
                        })
                        .await
                {
                    report_owner_failure(
                        Some(provider_account_id),
                        CodexDeliveryPort::PermissionAsk,
                        session_id,
                        error,
                    );
                }
            });
        };
        CodexServerRequestDecision::Held {
            on_sent,
            on_held: Some(Box::new(take_ask)),
        }
    }

    // The words a decline is followed by: its reason, or the corrected command or path, which
    // Codex's next ask for in the same turn then carries out on the card it was approved on.
    fn compose_steer_after(
        &self,
        session_id: SessionId,
        held: &CodexHeldApproval,
        answer: &ProviderPermissionAnswer,
    ) -> Option<String> {
        let correction = match answer {
            ProviderPermissionAnswer::Refuse { reason, .. } => {
                return reason.clone().filter(|reason| !reason.trim().is_empty());
            }
            ProviderPermissionAnswer::Allow { correction, .. } => correction.as_ref()?,
        };
        let is_command = matches!(held.action, ProviderAskAction::Command { .. });
        let corrected = if is_command {
            ProviderAskAction::Command {
                command: correction.edited_action.clone(),
            }
        } else {
            ProviderAskAction::FileChange {
                paths: vec![correction.edited_action.clone()],
            }
        };
        if let Some(turn_id) = &held.turn_id
            && let Some(key) = compose_correction_key(&corrected)
        {
            lock(&self.state)
                .corrections
                .entry(session_id)
                .or_default()
                .entry(turn_id.clone())
                .or_default()
                .insert(key, correction.approval_request_id);
        }
        Some(if is_command {
            format!(
                "The person changed this command before approving it. Run this instead: {}",
                correction.edited_action
            )
        } else {
            format!(
                "The person changed this path before approving it. Use this path instead: {}",
                correction.edited_action
            )
        })
    }

    fn take_held(
        &self,
        session_id: SessionId,
        request_id: &str,
    ) -> Option<HeldCard<CodexHeldApproval>> {
        let mut state = lock(&self.state);
        let held = state.held_approvals.get_mut(&session_id)?;
        let approval = held.remove(request_id);
        if held.is_empty() {
            state.held_approvals.remove(&session_id);
        }
        approval
    }

    fn withdraw_approval_card(
        &self,
        session_id: SessionId,
        provider_account_id: ProviderAccountId,
        request_id: String,
    ) {
        let Some(port) = self.dependencies.owners.permission_asks.port().cloned() else {
            return;
        };
        self.dependencies.tasks.spawn(async move {
            let withdrawal = ProviderPermissionAskWithdrawal {
                session_id,
                request_id,
            };
            if let Err(error) = port.withdraw_ask(withdrawal).await {
                report_owner_failure(
                    Some(provider_account_id),
                    CodexDeliveryPort::PermissionAsk,
                    session_id,
                    error,
                );
            }
        });
    }
}

// Steers `text` into the turn `turn_id` of `run_id` after its ask was answered, registered on the
// session's task first. A failed steer leaves the original answer in force.
async fn steer_after_answer(
    inbound: &CodexSessionInboundSender,
    run_id: RunId,
    turn_id: String,
    text: String,
) -> Result<(), DriverError> {
    let message_id =
        QueueItemId::try_from(mint_uuid_v7()).expect("a minted UUID is a queue item id");
    let input = async { Ok(vec![compose_codex_text_input(text)]) };
    steer_codex_run(
        inbound,
        run_id,
        Some(turn_id),
        message_id,
        CodexSteerContent::DeclineFollowUp,
        input,
    )
    .await
    .map(drop)
}

fn report_owner_failure(
    provider_account_id: Option<ProviderAccountId>,
    port: CodexDeliveryPort,
    session_id: SessionId,
    error: Box<dyn std::error::Error + Send + Sync>,
) {
    CodexTransportDiagnostic::PortDeliveryFailed {
        provider_account_id,
        port,
        session_id: Some(session_id),
        error,
    }
    .report();
}

fn refuse(reason: String) -> CodexServerRequestDecision {
    CodexServerRequestDecision::Answer {
        answer: CodexServerRequestAnswer::Refuse { reason },
        on_sent: None,
    }
}

// The ask's params as an object; params that do not read as one refuse the ask with why.
fn read_params(request: &CodexInboundServerRequest) -> Result<Map<String, Value>, String> {
    let method = request.method.method();
    let params =
        serde_json::from_str::<Value>(&decode_inbound_json(request.params.get().as_bytes()))
            .map_err(|error| {
                format!("The provider's \"{method}\" request's params could not be read: {error}")
            })?;
    match params {
        Value::Object(members) => Ok(members),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Array(_) => {
            Err(format!(
                "The provider's \"{method}\" request's params are not an object, so it is not \
                 asked."
            ))
        }
    }
}

fn remove_nested<Value>(
    by_session: &mut HashMap<SessionId, HashMap<String, Value>>,
    session_id: SessionId,
    turn_id: &str,
) {
    let Some(by_turn) = by_session.get_mut(&session_id) else {
        return;
    };
    by_turn.remove(turn_id);
    if by_turn.is_empty() {
        by_session.remove(&session_id);
    }
}
