//! A held request's answer in Claude Code's own words, and the rule an ask's answer made, kept
//! once the answer went: a question goes back as the question tool's `answers` and the picked
//! options' previews as its `annotations`, each keyed by the question's own text, through the
//! route it came by; an ask's allow hands back the call's input, corrected where the person
//! corrected it, with a project allow's rule for Claude Code to write; a refusal carries the
//! decline's reason.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::{join_all, try_join_all};
use serde_json::{Map, Value, json};
use sidekicks_contracts::approval::RememberedScopeKind;
use sidekicks_contracts::question::{QuestionAnswer, QuestionPrompt};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_provider::driver::diagnostics::DriverDiagnosticKind;
use sidekicks_provider::driver::question_answers::{
    QUESTION_UNSHOWN_REASON, read_question_answer_texts,
};
use sidekicks_provider::port::permission_ask::{
    DECLINED_REFUSAL, ProviderAnswerRule, ProviderAskAction, ProviderPermissionAnswer,
};
use sidekicks_provider::port::repository_reader::{RepositoryReader, RepositoryReading};
use sidekicks_provider::port::session_rules::SessionRulePort;
use sidekicks_std::port_registration::{PortRegistration, PortRegistrationError};
use sidekicks_workspace::git::GIT_ENTRY_NAME;

use crate::hooks::pause::ClaudeHookAnswer;
use crate::session::errors::record_unheard_claude_failure;
use crate::session::permissions::{
    ClaudePermissionsError, hold_claude_permission_sends, keep_claude_rule_in_flag_settings,
    read_claude_session_rules,
};
use crate::session::rules::{
    ClaudeProjectFolder, ClaudeRepository, ClaudeRulesError, compose_claude_project_allow_update,
};
use crate::session::slots::ClaudeSessionSlots;
use crate::session::state::LiveClaudeSession;
use crate::session::waiting_changes::ClaudeWaitingChanges;

// The input members a file tool names its file or folder by, in the order they are read.
const CLAUDE_PATH_MEMBERS: [&str; 3] = ["file_path", "notebook_path", "path"];

/// Why an ask its run did not admit is denied, which the agent reads in place of an answer.
pub(super) const UNADMITTED_ASK_REASON: &str =
    "The call belongs to a run that already ended or was cut, so it was not asked.";

/// How a question reached the daemon, which decides the shape its answer goes back in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ClaudeQuestionRoute {
    /// A `can_use_tool` ask on the question tool.
    Ask,
    /// The question hook, which holds the question tool at Sandboxed.
    Hook,
}

/// A question the person is asked, with the tool input its answer hands back.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeHeldQuestion {
    /// How it arrived.
    pub(crate) route: ClaudeQuestionRoute,
    /// The question tool's input as Claude Code sent it.
    pub(crate) input: Map<String, Value>,
    /// The questions as the card asks them, a malformed one left out.
    pub(crate) questions: Vec<QuestionPrompt>,
}

/// A tool ask the approval pipeline answers, with the input an allow hands back.
#[derive(Clone, Debug)]
pub(crate) struct ClaudeHeldAsk {
    /// The call's input as Claude Code sent it.
    pub(crate) input: Map<String, Value>,
    /// Command allows as proposed on this call, including any grouping.
    pub(crate) suggestions: Vec<Value>,
    /// What the call would do.
    pub(crate) action: ProviderAskAction,
    /// The call's tool-use id, whose command's window a refusal closes.
    pub(crate) tool_use_id: Option<String>,
}

/// What a made rule is kept with: the session's rules in force, the working folders' repositories,
/// the home folder of the place the sessions run in and how it spells paths.
pub(crate) struct ClaudeAnswerRules {
    /// Opens the session's guest when its files are in a distribution.
    pub(crate) spawner: sidekicks_platforms::Spawner,
    /// The approval pipeline's read of the rules in force.
    pub(crate) session_rules: Arc<PortRegistration<Arc<dyn SessionRulePort>>>,
    /// The daemon's reads of the working folders' repositories.
    pub(crate) repositories: Arc<PortRegistration<Arc<dyn RepositoryReader>>>,
    /// The home folder of the place the sessions run in.
    pub(crate) home_folder: PathBuf,
    /// How that place spells and compares paths.
    pub(crate) path_rules: PathRules,
    /// The changes each session's process has not taken, which a kept rule can end.
    pub(crate) waiting_changes: Arc<ClaudeWaitingChanges>,
}

/// Why a made rule could not be kept.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeAnswerRuleError {
    /// The distribution could not write the project rule.
    #[error(transparent)]
    Guest(#[from] sidekicks_provider::driver::contract::error::DriverError),
    /// The session's rules in force could not be read.
    #[error("the session's standing rules could not be read")]
    SessionRulesUnreadable(#[source] Box<dyn Error + Send + Sync>),
    /// The rule could not be handed to Claude Code or written.
    #[error(transparent)]
    Permissions(#[from] ClaudePermissionsError),
    /// The daemon's repository reads are not registered, so no project rule's file is known.
    #[error(transparent)]
    RepositoriesUnregistered(#[from] PortRegistrationError),
    /// A working folder's repository, or the owner of an entry it is placed by, could not be read,
    /// so where the project rule's file lies is not known.
    #[error("a project folder's repository could not be read")]
    RepositoryUnreadable(#[source] DomainError),
}

/// Why an ask's answer could not be composed; nothing was written.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeAskAnswerError {
    /// A correction names an action Claude Code takes no corrected form of.
    #[error("a Claude Code ask of this kind takes no corrected command or path")]
    CorrectionUnfit,
    /// The project allow's rule could not be composed.
    #[error(transparent)]
    ProjectAllow(#[from] ClaudeRulesError),
}

/// The question tool's answer in the shape its route takes: an ask's `allow` with the input, or
/// the question hook's `allow` with it, each carrying `answers`, one per answered question, and
/// `annotations` with the preview of each picked option that carried one; never `notes` or
/// `response`, since `response` replaces every answer the agent reads.
pub(crate) fn compose_claude_question_answer(
    question: &ClaudeHeldQuestion,
    answers: &[QuestionAnswer],
) -> Value {
    let mut updated_input = question.input.clone();
    updated_input.insert(
        "answers".to_owned(),
        Value::Object(compose_question_answers(&question.questions, answers)),
    );
    let annotations = compose_question_annotations(&question.questions, answers);
    if !annotations.is_empty() {
        updated_input.insert("annotations".to_owned(), Value::Object(annotations));
    }
    match question.route {
        ClaudeQuestionRoute::Ask => json!({"behavior": "allow", "updatedInput": updated_input}),
        ClaudeQuestionRoute::Hook => compose_pre_tool_use_allow(Some(updated_input)),
    }
}

/// The refusal of a question the questions card could not put to the person, in the shape its
/// route takes: an ask's deny, or the question hook's deny, each telling the agent it was not
/// answered.
pub(crate) fn compose_claude_question_refusal(route: ClaudeQuestionRoute) -> Value {
    match route {
        ClaudeQuestionRoute::Ask => compose_claude_ask_deny(QUESTION_UNSHOWN_REASON),
        ClaudeQuestionRoute::Hook => serde_json::to_value(ClaudeHookAnswer::Deny {
            reason: QUESTION_UNSHOWN_REASON.to_owned(),
        })
        .expect("a hook answer of strings always serializes"),
    }
}

/// A `can_use_tool` ask's deny, which Claude Code hands the agent with `message`.
pub(crate) fn compose_claude_ask_deny(message: &str) -> Value {
    json!({"behavior": "deny", "message": message})
}

/// Allows a tool at Sandboxed, including the question tool with its answered input.
pub(crate) fn compose_pre_tool_use_allow(updated_input: Option<Map<String, Value>>) -> Value {
    let mut output = Map::from_iter([
        ("hookEventName".to_owned(), Value::from("PreToolUse")),
        ("permissionDecision".to_owned(), Value::from("allow")),
    ]);
    if let Some(updated_input) = updated_input {
        output.insert("updatedInput".to_owned(), Value::Object(updated_input));
    }
    json!({"hookSpecificOutput": output})
}

/// The ask's answer in Claude Code's own words: an allow hands back the call's input, with the
/// command or path as the person corrected it, and a project allow its rule for Claude Code to
/// write into its own folder's local settings; a refusal carries the decline's reason, or the
/// decline words where it has none. Fails when a correction names an action of a kind Claude Code
/// takes no corrected form of, or the project allow's rule cannot be composed.
pub(crate) fn compose_claude_ask_answer(
    ask: &ClaudeHeldAsk,
    answer: &ProviderPermissionAnswer,
    path_rules: PathRules,
) -> Result<Value, ClaudeAskAnswerError> {
    let (correction, made_rule) = match answer {
        ProviderPermissionAnswer::Refuse { reason, .. } => {
            // Claude Code hands the model an empty message as an error result the API refuses.
            return Ok(compose_claude_ask_deny(
                reason.as_deref().unwrap_or(DECLINED_REFUSAL),
            ));
        }
        ProviderPermissionAnswer::Allow {
            correction,
            made_rule,
            ..
        } => (correction, made_rule),
    };
    let updated_input = match correction {
        Some(correction) => with_edited_action(ask, &correction.edited_action)?,
        None => ask.input.clone(),
    };
    let mut allow = Map::from_iter([
        ("behavior".to_owned(), Value::from("allow")),
        ("updatedInput".to_owned(), Value::Object(updated_input)),
    ]);
    if let Some(made) = made_rule {
        if ask.action.command_line().is_some() {
            if !ask.suggestions.is_empty() && !covers_destructive_git(&made.rule) {
                let destination = match made.rule.kind {
                    RememberedScopeKind::Session => "session",
                    RememberedScopeKind::Project => "localSettings",
                };
                let mut updates = ask.suggestions.clone();
                for update in &mut updates {
                    update["destination"] = Value::from(destination);
                }
                allow.insert("updatedPermissions".to_owned(), Value::Array(updates));
            }
        } else if made.rule.kind == RememberedScopeKind::Project
            && let Some(update) = compose_claude_project_allow_update(&made.rule, path_rules)?
        {
            allow.insert("updatedPermissions".to_owned(), json!([update]));
        }
    }
    Ok(Value::Object(allow))
}

// The question tool's `answers`, keyed by each question's own text, as Claude Code reads them; a
// key by header loses the answer. Several picks join with a comma; a skipped question has no key.
fn compose_question_answers(
    questions: &[QuestionPrompt],
    answers: &[QuestionAnswer],
) -> Map<String, Value> {
    questions
        .iter()
        .enumerate()
        .filter_map(|(index, question)| {
            let texts = read_question_answer_texts(answers.get(index));
            (!texts.is_empty()).then(|| {
                (
                    question.text.as_str().to_owned(),
                    Value::from(texts.join(", ")),
                )
            })
        })
        .collect()
}

// The question tool's `annotations`, keyed by each question's own text: the preview of the option
// picked, the first of several picked that carries one; a question whose pick carries none, or
// whose answer was typed or skipped, has no key.
fn compose_question_annotations(
    questions: &[QuestionPrompt],
    answers: &[QuestionAnswer],
) -> Map<String, Value> {
    questions
        .iter()
        .zip(answers)
        .filter_map(|(question, answer)| {
            let QuestionAnswer::Picked { labels } = answer else {
                return None;
            };
            let preview = labels.as_slice().iter().find_map(|label| {
                question
                    .options
                    .iter()
                    .find(|option| option.label == *label)?
                    .preview
                    .as_deref()
            })?;
            Some((
                question.text.as_str().to_owned(),
                json!({"preview": preview}),
            ))
        })
        .collect()
}

// The input with the command or path the person corrected in place of the one the call named.
fn with_edited_action(
    ask: &ClaudeHeldAsk,
    edited_action: &str,
) -> Result<Map<String, Value>, ClaudeAskAnswerError> {
    let mut input = ask.input.clone();
    let member = match &ask.action {
        ProviderAskAction::Command { .. } => "command",
        ProviderAskAction::FileChange { .. }
        | ProviderAskAction::FileRead { .. }
        | ProviderAskAction::Search { .. } => CLAUDE_PATH_MEMBERS
            .into_iter()
            .find(|member| input.get(*member).is_some_and(Value::is_string))
            .ok_or(ClaudeAskAnswerError::CorrectionUnfit)?,
        ProviderAskAction::CommandInput { .. }
        | ProviderAskAction::Network { .. }
        | ProviderAskAction::Tool { .. } => return Err(ClaudeAskAnswerError::CorrectionUnfit),
    };
    input.insert(member.to_owned(), Value::from(edited_action));
    Ok(input)
}

impl ClaudeAnswerRules {
    /// Keeps the rule an answer made, once the answer went: a session rule by resending the live
    /// session's permissions with it; a project rule in each of the project's working folders,
    /// then in the permissions of every live process among `slots` of the project's sessions.
    /// Fails as the rules in force cannot be read or the rule cannot be handed over or written; a
    /// project rule's resend that fails is recorded against its session instead.
    pub(crate) async fn keep(
        &self,
        live: &LiveClaudeSession,
        made: &ProviderAnswerRule,
        slots: &ClaudeSessionSlots,
    ) -> Result<(), ClaudeAnswerRuleError> {
        if covers_destructive_git(&made.rule) {
            return Ok(());
        }
        if made.rule.kind == RememberedScopeKind::Session {
            self.keep_in_flag_settings(live, &made.rule).await?;
            return Ok(());
        }
        let guest = live.spawn_bound_legs.guest.as_deref();
        let edit = crate::session::rules::project::Edit::Grant {
            own_path: live.spawn_bound_legs.working_directory.clone(),
            project_folders: made.project_folders.clone(),
            home_folder: guest
                .map_or(&self.home_folder, |home| &home.user_home)
                .clone(),
            rule: made.rule.clone(),
        };
        if let Some(guest) = guest {
            edit.send(&self.spawner, guest).await?;
        } else {
            edit.apply(&**self.repositories.require_port()?).await?;
        }
        // A Sandboxed session's commands take no host from a repository's settings file, so every
        // live process of the project gets the rule in its flag settings too. The rule stands once
        // its files hold it: a process that misses it is recorded, and takes it with its session's
        // next send or launch.
        let resends = made
            .project_sessions
            .iter()
            .filter_map(|session_id| slots.live_session(*session_id))
            .map(|project_live| async move {
                if let Err(error) = self.keep_in_flag_settings(&project_live, &made.rule).await {
                    record_unheard_claude_failure(
                        DriverDiagnosticKind::ProjectRuleResendFailed,
                        project_live.session_id,
                        "handing the project rule to the session's process",
                        &error,
                    );
                }
            });
        join_all(resends).await;
        Ok(())
    }

    // Resends `live`'s permissions with the rules in force on its session and `rule` in place of
    // any with its kind, action and subject, then reports the changes the resend ended.
    async fn keep_in_flag_settings(
        &self,
        live: &LiveClaudeSession,
        rule: &ProviderAskRule,
    ) -> Result<(), ClaudeAnswerRuleError> {
        let turn = hold_claude_permission_sends(live.session_id).await;
        let standing = read_claude_session_rules(&self.session_rules, live.session_id)
            .await
            .map_err(ClaudeAnswerRuleError::SessionRulesUnreadable)?;
        let path_rules = if live.spawn_bound_legs.guest.is_some() {
            PathRules::Posix
        } else {
            self.path_rules
        };
        keep_claude_rule_in_flag_settings(&turn, live, rule, &standing, path_rules).await?;
        drop(turn);
        self.waiting_changes.report(live).await;
        Ok(())
    }
}

/// `working_folder` with what Claude Code reads to place its project settings, from its
/// repository `reading` where it sits in one.
pub(crate) fn claude_project_folder<'a>(
    working_folder: &'a Path,
    reading: Option<&'a (RepositoryReading, bool)>,
) -> ClaudeProjectFolder<'a> {
    ClaudeProjectFolder {
        working_folder,
        repository: reading.map(|(reading, is_owned_by_user)| ClaudeRepository {
            root: &reading.root,
            common_git_folder: &reading.common_git_folder,
            is_owned_by_user: *is_owned_by_user,
        }),
    }
}

/// The repository of `working_folder`, with whether the person owns its root and the `.git` and
/// `.claude` entries Claude Code reads its project settings beside; `None` outside git. Fails with
/// the refusal of the repository's read or of an owner's read.
pub(crate) async fn read_claude_repository(
    repositories: &dyn RepositoryReader,
    working_folder: &Path,
) -> Result<Option<(RepositoryReading, bool)>, DomainError> {
    let Some(reading) = repositories.read_repository(working_folder).await? else {
        return Ok(None);
    };
    let owned = try_join_all(
        [
            reading.root.clone(),
            reading.root.join(GIT_ENTRY_NAME),
            reading.root.join(".claude"),
        ]
        .map(|entry| async move { repositories.is_owned_by_user(&entry).await }),
    )
    .await?;
    let is_owned_by_user = owned.into_iter().all(|is_owned| is_owned);
    Ok(Some((reading, is_owned_by_user)))
}

#[cfg(test)]
mod tests {
    use serde_json::Map;
    use sidekicks_platforms::PathRules;
    use sidekicks_provider::port::permission_ask::{ProviderAskAction, ProviderPermissionAnswer};

    use super::{ClaudeHeldAsk, compose_claude_ask_answer};

    // A decline with no words still tells the model why, since an empty message ends every later
    // turn with the API's refusal. Killed by sending the missing reason as an empty message.
    #[test]
    fn a_decline_with_no_reason_carries_words() {
        let ask = ClaudeHeldAsk {
            suggestions: Vec::new(),
            input: Map::new(),
            action: ProviderAskAction::Command {
                command: "ls".to_owned(),
            },
            tool_use_id: None,
        };
        let refusal = ProviderPermissionAnswer::Refuse {
            reason: None,
            made_rule: None,
        };

        let answer = compose_claude_ask_answer(&ask, &refusal, PathRules::NATIVE)
            .expect("a refusal always composes");

        assert_eq!(answer["behavior"], "deny");
        assert!(
            answer["message"]
                .as_str()
                .is_some_and(|message| !message.is_empty())
        );
    }
}
