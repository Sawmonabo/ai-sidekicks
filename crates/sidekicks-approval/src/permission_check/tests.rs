//! The permission check over the approval fixture: rules recorded through answered cards, and
//! provider asks decided in the check's order; a workflow step's actions are tested in
//! `step_actions`. The fixture is shared with the permission asks' tests.

use std::sync::{Arc, Mutex};

use rstest::rstest;
use serde_json::json;
use sidekicks_contracts::approval::action::ApprovalEditFollowUp;
use sidekicks_contracts::approval::holder::ApprovalHolder;
use sidekicks_contracts::approval::{
    ApprovalCategory, ApprovalDecision, ApprovalRequestId, ApprovalResolveRequest,
    RememberedRuleSense, RememberedScopeKind,
};
use sidekicks_contracts::session::controls::methods::PermissionLevel;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_policy::ask_rule::{CommandPattern, ProviderAskRule};
use sidekicks_policy::authorizer::Authorizer;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_provider::callback_tools::host::CallbackToolApprovalOutcome;
use sidekicks_provider::driver::stand_in_providers::STAND_IN_PROVIDERS;
use sidekicks_provider::port::permission_ask::{
    CommandRuleOffer, CommandSyntax, ProviderAnswerRule, ProviderAskAction, ProviderPermissionAsk,
};
use sidekicks_provider::run::posture::ExecutionPostureService;
use sidekicks_std::mutex_lock::lock;
use sidekicks_workflow::runs::step_action::{StepAction, StepActionCheck};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

use super::test_fixture::{TestPermissionCheck, test_permission_check};
use super::{
    PermissionCheck, PermissionCheckError, ProviderAskVerdict, ToolCallVerdict, card_input_digest,
};
use crate::request_create::{ApprovalRequestCreateRequest, ApprovalRequestOrigin};
use crate::rules::{ApprovalRules, ProviderRuleChange};
use crate::service::tests::{ApprovalFixture, from_json, held_by_a_live_call};

/// The approval fixture with the permission check and the rules over it.
pub(crate) struct CheckFixture {
    /// The session, its run and the approval service.
    pub(crate) approvals: ApprovalFixture,
    /// The rules in force.
    pub(crate) rules: Arc<ApprovalRules>,
    /// The bound every line is read under.
    pub(crate) shell_lines: Arc<ShellLineReadingBound>,
    /// The check under test.
    pub(crate) check: Arc<PermissionCheck>,
    /// Each live run's posture, none until a test sets one.
    pub(crate) postures: Arc<ExecutionPostureService>,
    /// Every rule the rules handed a provider to take out of force, oldest first.
    provider_rule_calls: Arc<Mutex<Vec<ProviderRuleChange>>>,
    /// The home for posture files.
    _home: TempDir,
}

impl CheckFixture {
    /// The fixture, its run's holds reaching no engine.
    pub(crate) async fn new() -> Self {
        Self::deciding_by(None).await
    }

    /// The fixture deciding workflow starts by `authorizer`, the built-in rules where `None`.
    pub(crate) async fn deciding_by(authorizer: Option<Authorizer>) -> Self {
        Self::over(
            ApprovalFixture::with_workflow_tables(false).await,
            authorizer,
        )
    }

    /// The fixture, its run's holds moving its run.
    pub(crate) async fn moving_its_run() -> Self {
        Self::over(ApprovalFixture::new().await, None)
    }

    fn over(approvals: ApprovalFixture, authorizer: Option<Authorizer>) -> Self {
        let home = tempfile::tempdir().expect("a home folder");
        let TestPermissionCheck {
            rules,
            shell_lines,
            check,
            postures,
            provider_rule_calls,
        } = test_permission_check(
            &approvals.database.path(),
            &approvals.events,
            &approvals.writer,
            &approvals.service,
            home.path(),
            authorizer,
        );
        Self {
            approvals,
            rules,
            shell_lines,
            check,
            postures,
            provider_rule_calls,
            _home: home,
        }
    }

    /// Every rule the rules handed a provider to take out of force, oldest first.
    pub(crate) fn provider_rule_calls(&self) -> Vec<ProviderRuleChange> {
        lock(&self.provider_rule_calls).clone()
    }

    /// The provider's ask on the fixture's run for `action`, which keeps session and project rules.
    pub(crate) fn ask(&self, request_id: &str, action: ProviderAskAction) -> ProviderPermissionAsk {
        ProviderPermissionAsk {
            agent_notes: None,
            session_id: self.approvals.session_id,
            run_id: self.approvals.run_id,
            request_id: request_id.to_owned(),
            tool_name: "Bash".to_owned(),
            input: json!({}),
            command_rule: action
                .command_line()
                .map(|command| CommandRuleOffer::Exact {
                    project_prefix: Some(command.to_owned()),
                }),
            edit_follow_up: action
                .corrected_subject()
                .map(|_| ApprovalEditFollowUp::MatchApproved),
            action,
            rule_scopes: vec![RememberedScopeKind::Session, RememberedScopeKind::Project],
            is_provider_flagged: false,
            is_asked_by_rule: false,
            tool_call_id: None,
            prompt: None,
            mcp_tool: None,
            correction_of: None,
        }
    }

    /// Records a session rule of `sense` over `subject` for actions like `action`, as an answered
    /// card of a provider ask makes one, or of the daemon's own card where `is_daemon_kept`.
    async fn remember(
        &self,
        action: ProviderAskAction,
        subject: &str,
        sense: RememberedRuleSense,
        is_daemon_kept: bool,
    ) {
        let mut descriptor = json!({
            "subject": subject,
            "standingAllowOffered": true,
            "projectScopeOffered": false,
            "editable": false,
            "action": action,
        });
        if action.command_line().is_some() && !is_daemon_kept {
            descriptor["commandRule"] = json!(CommandRuleOffer::Suggested {
                patterns: vec![CommandPattern {
                    native: format!("{subject} *"),
                    prefix: Some(subject.to_owned())
                }],
            });
        }
        let card = self
            .approvals
            .service
            .create(
                ApprovalRequestCreateRequest {
                    session_id: self.approvals.session_id,
                    holder: ApprovalHolder::Run {
                        run_id: self.approvals.run_id,
                    },
                    requested_by: from_json(json!("agent")),
                    category: ApprovalCategory::NetworkAccess,
                    scope: from_json(json!(subject)),
                    resource_descriptor: from_json(descriptor),
                },
                ApprovalRequestOrigin {
                    ask_id: (!is_daemon_kept).then(|| from_json(json!(mint_uuid_v7()))),
                    tool_call_id: None,
                    input_digest: None,
                },
                None,
            )
            .await
            .expect("the rule's card is raised");
        let decision = match sense {
            RememberedRuleSense::Allow => ApprovalDecision::Approved,
            RememberedRuleSense::Block => ApprovalDecision::Rejected,
        };
        let request: ApprovalResolveRequest = from_json(json!({
            "decision": decision,
            "approvalRequestId": card.approval_request_id,
            "clientResolutionId": mint_uuid_v7().to_string(),
            "rememberedScope": { "kind": "session", "pattern": subject, "sense": sense },
        }));
        let hold = self.rules.hold_write().await;
        let resolved = self
            .approvals
            .service
            .resolve(
                &request,
                from_json(json!("device-1")),
                Some(&hold),
                held_by_a_live_call,
            )
            .await
            .expect("the rule's card is answered");
        if is_daemon_kept {
            return;
        }
        let made = ProviderAnswerRule {
            rule: ProviderAskRule {
                kind: RememberedScopeKind::Session,
                sense,
                action: crate::ask_description::rule_action(&action),
                command_patterns: Vec::new(),
                subject: subject.to_owned(),
            },
            project_folders: Vec::new(),
            project_sessions: Vec::new(),
        };
        self.rules
            .record(hold, &resolved.request, &made)
            .await
            .expect("the rule is recorded");
    }

    /// Approves a card on the run whose command the person corrected to `corrected`.
    pub(crate) async fn approve_corrected(&self, corrected: &str) -> ApprovalRequestId {
        let card = self
            .approvals
            .raise("git push")
            .await
            .expect("the card is raised");
        let request: ApprovalResolveRequest = from_json(json!({
            "decision": "approved",
            "approvalRequestId": card.approval_request_id,
            "clientResolutionId": mint_uuid_v7().to_string(),
            "editedAction": corrected,
        }));
        self.approvals
            .service
            .resolve(
                &request,
                from_json(json!("device-1")),
                None,
                held_by_a_live_call,
            )
            .await
            .expect("the correction is approved");
        card.approval_request_id
    }

    /// How the check settles `ask`, in words a case compares.
    pub(crate) async fn verdict(&self, ask: &ProviderPermissionAsk) -> String {
        self.verdict_unless_withdrawn(ask, &CancellationToken::new())
            .await
    }

    /// How the check settles `ask` under `withdrawal`, in words a case compares.
    async fn verdict_unless_withdrawn(
        &self,
        ask: &ProviderPermissionAsk,
        withdrawal: &CancellationToken,
    ) -> String {
        let ask_id: NonEmptyText = from_json(json!(mint_uuid_v7()));
        let verdict = match self
            .check
            .check_provider_ask(ask, &ask_id, card_input_digest(ask), withdrawal)
            .await
        {
            Ok(verdict) => verdict,
            Err(PermissionCheckError::Withdrawn) => return "withdrawn".to_owned(),
            Err(failure) => panic!("the check failed: {failure}"),
        };
        match verdict {
            ProviderAskVerdict::Allowed | ProviderAskVerdict::AgentNote(_) => "allowed".to_owned(),
            ProviderAskVerdict::AnsweredByRule(rule) => format!("rule {}", rule.subject),
            ProviderAskVerdict::Denied { refusal } => format!("denied: {refusal}"),
            ProviderAskVerdict::CardRaised(card) => self.card_words(&card.approval_request_id),
        }
    }

    /// How the check settles a workflow step's `action` at `level`, in words a case compares.
    async fn step_verdict(&self, level: PermissionLevel, action: &StepAction) -> String {
        let verdict = self
            .check
            .check_step_action(self.step_check(level, action))
            .await
            .expect("the check decides");
        match verdict {
            ToolCallVerdict::Settled(CallbackToolApprovalOutcome::Allow { basis }) => {
                format!("allowed by {basis:?}")
            }
            ToolCallVerdict::Settled(CallbackToolApprovalOutcome::Deny { reason, .. }) => {
                format!("denied: {reason}")
            }
            ToolCallVerdict::CardRaised(card) => self.card_words(&card.approval_request_id),
        }
    }

    /// The check of a workflow step's `action` at `level` on the fixture's run, asked by the step.
    pub(crate) fn step_check(
        &self,
        level: PermissionLevel,
        action: &StepAction,
    ) -> StepActionCheck {
        StepActionCheck {
            session_id: self.approvals.session_id,
            step: self.approvals.action_step(),
            admission: None,
            cancel: CancellationToken::new(),
            provider: Some(from_json(json!(STAND_IN_PROVIDERS[0].id))),
            requested_by: NonEmptyText::new(STEP_ASKER.to_owned()).expect("a step's name"),
            level,
            action: action.clone(),
        }
    }

    // A raised card in words: whether it offers a standing rule.
    fn card_words(&self, card: &ApprovalRequestId) -> String {
        let (_category, _subject, offered) = self.card_offer(card);
        format!("card offering a rule: {offered}")
    }

    // A raised card's category, the words its rule would name, and whether it offers that rule.
    fn card_offer(&self, card: &ApprovalRequestId) -> (String, String, bool) {
        self.approvals
            .database
            .reader()
            .query_row(
                "SELECT category, json_extract(resource_descriptor, '$.subject'),
                        json_extract(resource_descriptor, '$.standingAllowOffered')
                 FROM approval_requests WHERE id = ?1",
                [card.text().as_str()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .expect("the test reads the card")
    }
}

/// One provider ask the check decides, after the rules and answers its case sets up.
#[derive(Clone, Copy, Debug)]
enum AskCase {
    /// The first stand-in provider's background work, an allow over it in force.
    BackgroundWorkUnderAllow,
    /// A host a block in force names.
    BlockedHost,
    /// A plain removal on a session at Reviewed, with no rule in force over it.
    RemovalAtReviewed,
    /// An ask carrying out an approved correction, twice.
    CorrectionTwice,
    /// An ask the provider's own check flagged, an allow over it in force.
    FlaggedUnderAllow,
    /// An ask an allow in force answers.
    AllowedByRule,
    /// A line with an unterminated quote.
    UnterminatedQuote,
}

// Each step answers in its turn: the daemon's own refusal before any rule, a block before
// anything else, one correction spent once, an allow only where one may stand, a line not read
// whole names no rule, and a removal at Reviewed reaches the person. Killed by an allow answering
// before the daemon's own refusal or a block, by dropping any step, by a second use of a
// correction, by an allow standing on a flagged ask, by a subject read from a line not read
// whole, and by the check answering a removal itself, for its command or the session's level.
#[rstest]
#[case::background_work(AskCase::BackgroundWorkUnderAllow, &[BACKGROUND_WORK_DENIAL])]
#[case::blocked_host(AskCase::BlockedHost, &[BLOCKED_DENIAL])]
#[case::removal_at_reviewed(AskCase::RemovalAtReviewed, &["card offering a rule: false"])]
#[case::correction_twice(AskCase::CorrectionTwice, &["allowed", "card offering a rule: true"])]
#[case::flagged(AskCase::FlaggedUnderAllow, &["card offering a rule: false"])]
#[case::allowed_by_rule(AskCase::AllowedByRule, &["rule git reset", "card offering a rule: false"])]
#[case::unterminated_quote(AskCase::UnterminatedQuote, &["card offering a rule: false"])]
#[tokio::test]
async fn a_provider_ask_is_answered_by_the_first_step_that_settles_it(
    #[case] case: AskCase,
    #[case] expected: &[&str],
) {
    let fixture = CheckFixture::new().await;
    let asks = match case {
        AskCase::BackgroundWorkUnderAllow => {
            fixture
                .remember(
                    command("stand-in-a daemon"),
                    "stand-in-a daemon",
                    RememberedRuleSense::Allow,
                    false,
                )
                .await;
            vec![fixture.ask("ask-1", command("stand-in-a daemon"))]
        }
        AskCase::BlockedHost => {
            let host = ProviderAskAction::Network {
                host: "example.com".to_owned(),
                url: None,
            };
            fixture
                .remember(
                    host.clone(),
                    "example.com",
                    RememberedRuleSense::Allow,
                    false,
                )
                .await;
            fixture
                .remember(
                    host.clone(),
                    "example.com",
                    RememberedRuleSense::Block,
                    false,
                )
                .await;
            vec![fixture.ask("ask-1", host)]
        }
        AskCase::RemovalAtReviewed => {
            fixture
                .approvals
                .execute("UPDATE sessions SET permission_level = 'reviewed'");
            vec![ProviderPermissionAsk {
                command_rule: None,
                ..fixture.ask("ask-1", command("rm -rf build"))
            }]
        }
        AskCase::CorrectionTwice => {
            let card = fixture.approve_corrected("git push --dry-run").await;
            let ask = ProviderPermissionAsk {
                correction_of: Some(card),
                ..fixture.ask("ask-1", command("git push --dry-run"))
            };
            vec![ask.clone(), ask]
        }
        AskCase::FlaggedUnderAllow => {
            fixture
                .remember(
                    command("git push"),
                    "git push",
                    RememberedRuleSense::Allow,
                    false,
                )
                .await;
            vec![ProviderPermissionAsk {
                is_provider_flagged: true,
                ..fixture.ask("ask-1", command("git push"))
            }]
        }
        AskCase::AllowedByRule => {
            fixture
                .remember(
                    command("git reset"),
                    "git reset",
                    RememberedRuleSense::Allow,
                    false,
                )
                .await;
            ["git reset file.txt", "git reset --hard"]
                .into_iter()
                .map(|line| ProviderPermissionAsk {
                    command_rule: Some(CommandRuleOffer::Suggested {
                        patterns: vec![CommandPattern {
                            native: "git reset file.txt *".to_owned(),
                            prefix: Some("git reset file.txt".to_owned()),
                        }],
                    }),
                    ..fixture.ask(line, command(line))
                })
                .collect()
        }
        AskCase::UnterminatedQuote => {
            vec![ProviderPermissionAsk {
                command_rule: None,
                ..fixture.ask("ask-1", command("git push \"unterminated"))
            }]
        }
    };
    let mut verdicts = Vec::new();
    for ask in &asks {
        verdicts.push(fixture.verdict(ask).await);
    }
    // The background-work refusal is the provider's own words, read from its descriptor.
    let background_work_refusal = STAND_IN_PROVIDERS[0]
        .background_work
        .as_ref()
        .map(|work| format!("denied: {}", work.refusal))
        .expect("the first stand-in declares background work");
    let expected: Vec<String> = expected
        .iter()
        .map(|verdict| match *verdict {
            BACKGROUND_WORK_DENIAL => background_work_refusal.clone(),
            other => other.to_owned(),
        })
        .collect();
    assert_eq!(verdicts, expected);
}

// Stands for the refusal of a provider's background work, which its descriptor words.
const BACKGROUND_WORK_DENIAL: &str = "denied: background work";

// How a block in force on the session settles an ask.
const BLOCKED_DENIAL: &str = "denied: A rule in force on this session blocks this.";

// An ask taken back before its correction is carried out spends nothing: it settles withdrawn,
// and the same ask checked again is allowed by the correction. Killed by checking the withdrawal
// only after the correction is spent.
#[tokio::test]
async fn a_withdrawn_ask_leaves_its_correction_unspent() {
    let fixture = CheckFixture::new().await;
    let card = fixture.approve_corrected("git push --dry-run").await;
    let ask = ProviderPermissionAsk {
        correction_of: Some(card),
        ..fixture.ask("ask-1", command("git push --dry-run"))
    };
    let withdrawn = CancellationToken::new();
    withdrawn.cancel();
    assert_eq!(
        fixture.verdict_unless_withdrawn(&ask, &withdrawn).await,
        "withdrawn"
    );
    assert_eq!(fixture.verdict(&ask).await, "allowed");
}

fn command(line: &str) -> ProviderAskAction {
    ProviderAskAction::Command {
        syntax: CommandSyntax::Shell,
        command: line.to_owned(),
    }
}

// Who asks on a step's card.
const STEP_ASKER: &str = "workflow-step";

mod step_actions;
