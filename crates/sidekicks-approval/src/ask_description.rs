//! Maps a provider ask to its card. The action is always the complete call. Only the provider
//! can propose a command rule, which can name fewer words than the call would run.

use std::borrow::Cow;

use sidekicks_contracts::approval::{ApprovalCategory, ApprovalScope, RememberedScopeKind};
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::mcp::server::McpServerBindingRef;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::wire::text::{NonEmptyText, is_ecmascript_whitespace};
use sidekicks_policy::ask_rule::CommandPattern;
use sidekicks_policy::shell_commands::reading_bound::ShellLineReadingBound;
use sidekicks_policy::shell_commands::{ShellLineReader, ShellLineReading};
use sidekicks_provider::port::permission_ask::{
    CommandRuleOffer, CommandSyntax, McpToolAsk, ProviderAskAction, ProviderPermissionAsk,
};
use sidekicks_std::text_cut::cut_to_code_points;
use tokio::task::JoinError;

use crate::request_create::ApprovalResourceDescriptor;

/// A provider ask as the approval service raises it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProviderAskDescription {
    /// What the ask is about.
    pub(crate) category: ApprovalCategory,
    /// The target as free text, else the tool's name, else the action's kind.
    pub(crate) scope: ApprovalScope,
    /// The full subject for matching a rule, even when it cannot fit on the wire.
    pub(crate) rule_subject: Option<String>,
    /// The entire literal command, if it can safely match a project prefix.
    pub(crate) command_words: Option<Vec<String>>,
    /// Whether a standing allow may answer this ask.
    pub(crate) may_allow_stand: bool,
    /// What the card draws.
    pub(crate) resource_descriptor: ApprovalResourceDescriptor,
}

/// Records the tool's own name for cards and matches, preserving the delivered name for the
/// provider's rule files and hooks. An unresolved call keeps its delivered spelling.
pub(crate) fn set_tool_target(ask: &mut ProviderPermissionAsk) {
    if let Some(tool) = &ask.mcp_tool
        && tool.binding.is_some()
        && let Some(name) = &tool.tool_name
        && let ProviderAskAction::Tool { tool_name } = &mut ask.action
    {
        name.as_str().clone_into(tool_name);
    }
}

/// The server binding the provider identified for this tool call.
pub(crate) fn tool_binding(ask: &ProviderPermissionAsk) -> Option<&McpServerBindingRef> {
    ask.mcp_tool.as_ref()?.binding.as_ref()
}

/// Describe a provider ask using the command check's category and literal words. A missing
/// target falls back to the tool name or action kind so the person can still answer the ask.
pub(crate) fn describe_provider_ask(
    reading: Option<&ShellLineReading>,
    ask: &ProviderPermissionAsk,
    command_category: ApprovalCategory,
) -> ProviderAskDescription {
    let action = &ask.action;
    let category = match action {
        ProviderAskAction::Command { .. } => command_category,
        ProviderAskAction::FileChange { .. } => ApprovalCategory::FileWrite,
        ProviderAskAction::Network { .. } => ApprovalCategory::NetworkAccess,
        ProviderAskAction::CommandInput { .. }
        | ProviderAskAction::FileRead { .. }
        | ProviderAskAction::Search { .. }
        | ProviderAskAction::Tool { .. } => ApprovalCategory::ToolExecution,
    };
    let derived_subject = match (&ask.action, &ask.command_rule) {
        (ProviderAskAction::Command { command, .. }, Some(CommandRuleOffer::Exact { .. })) => {
            Some(command.clone())
        }
        (ProviderAskAction::Command { .. }, Some(CommandRuleOffer::Suggested { patterns })) => {
            Some(
                patterns
                    .iter()
                    .map(CommandPattern::subject)
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        }
        (ProviderAskAction::Command { .. }, None) => None,
        _ if ask.mcp_tool.is_some() => ask
            .mcp_tool
            .as_ref()
            .filter(|tool| tool.is_resolved())
            .and_then(|tool| tool.tool_name.as_ref())
            .map(|name| name.as_str().to_owned()),
        (ProviderAskAction::Search { path: None, .. }, _) => Some(ask.tool_name.clone()),
        _ => action_subject(action).map(str::to_owned),
    };
    let scope = bounded_wire_text(&target_text_of(action))
        .or_else(|| bounded_wire_text(&ask.tool_name))
        .unwrap_or_else(|| {
            let kind: &'static str = ToolCallActionKind::from(action).into();
            ApprovalScope::new(kind.to_owned()).expect("an action kind's wire word is a scope")
        });
    let subject = derived_subject.as_deref().and_then(bounded_wire_text);
    // A subject the wire bound had to change no longer says exactly what the rule would cover.
    let is_subject_exact =
        subject.as_ref().map(ApprovalScope::as_str) == derived_subject.as_deref();
    let may_allow_stand = !ask.rule_scopes.is_empty()
        && allows_replay(ask)
        && may_allow_stand_over(category, derived_subject.as_deref());
    let standing_allow_offered = may_allow_stand && is_subject_exact;
    let project_prefix = ask
        .command_rule
        .as_ref()
        .and_then(CommandRuleOffer::project_prefix);
    let project_fits = project_prefix
        .is_none_or(|prefix| bounded_wire_text(prefix).is_some_and(|text| text.as_str() == prefix));
    ProviderAskDescription {
        category,
        command_words: reading
            .filter(|_| may_allow_stand)
            .and_then(ShellLineReading::plain_command_words),
        rule_subject: derived_subject,
        may_allow_stand,
        resource_descriptor: ApprovalResourceDescriptor {
            approval_purpose: None,
            terminal: None,
            subject: subject.unwrap_or_else(|| scope.clone()),
            command_rule: ask.command_rule.clone(),
            standing_allow_offered,
            project_scope_offered: standing_allow_offered
                && project_fits
                && ask.rule_scopes.contains(&RememberedScopeKind::Project),
            editable: action.corrected_subject().is_some(),
            edit_follow_up: ask.edit_follow_up,
            action: Some(action.clone()),
            // A tool named with no text is no tool name.
            tool_name: NonEmptyText::new(ask.tool_name.clone()),
            tool_server: tool_binding(ask).cloned(),
            // A prompt with no text is no prompt.
            prompt: ask.prompt.clone().and_then(NonEmptyText::new),
        },
        scope,
    }
}

/// A search is authorized as a read of its directory or by tool name for the default directory.
pub(crate) fn rule_action(action: &ProviderAskAction) -> ToolCallActionKind {
    if let ProviderAskAction::Search { path, .. } = action {
        return if path.is_some() {
            ToolCallActionKind::FileRead
        } else {
            ToolCallActionKind::Tool
        };
    }
    ToolCallActionKind::from(action)
}

/// What a hook can identify from the call itself, before the provider proposes a rule.
pub(crate) fn action_subject(action: &ProviderAskAction) -> Option<&str> {
    match action {
        // A PowerShell command can be edited, but never matches a shell rule.
        ProviderAskAction::Command {
            syntax: CommandSyntax::PowerShell,
            ..
        } => None,
        ProviderAskAction::Network { host, .. } => Some(host),
        ProviderAskAction::Tool { tool_name } => Some(tool_name),
        ProviderAskAction::Command {
            syntax: CommandSyntax::Shell,
            ..
        }
        | ProviderAskAction::CommandInput { .. }
        | ProviderAskAction::FileChange { .. }
        | ProviderAskAction::FileRead { .. }
        | ProviderAskAction::Search { .. } => action.corrected_subject(),
    }
}

/// Reads `action`'s command line once, on its own reader under the daemon-wide `shell_lines`
/// bound. Actions without a shell command, including a native PowerShell tool, supply
/// no Bash reading. Fails when `work` panics.
pub(crate) async fn read_command_line<T: Send + 'static>(
    shell_lines: &ShellLineReadingBound,
    action: &ProviderAskAction,
    work: impl FnOnce(&mut ShellLineReader, Option<&ShellLineReading>) -> T + Send + 'static,
) -> Result<T, JoinError> {
    let line = action
        .command_line()
        .filter(|_| action.command_syntax() == Some(CommandSyntax::Shell))
        .map(str::to_owned);
    shell_lines
        .read(line.as_ref().map_or(0, String::len), move |reader| {
            let reading = line.map(|line| reader.read(&line));
            work(reader, reading.as_deref())
        })
        .await
}

/// Whether a standing allow may stand on an action of `category` whose rule names `subject`,
/// whoever raised its card: never on destructive git, and never without a subject to name.
pub(crate) fn may_allow_stand_over(category: ApprovalCategory, subject: Option<&str>) -> bool {
    category != ApprovalCategory::DestructiveGit && subject.is_some()
}

/// `text` as the wire carries a scope or a subject: no NUL, cut to the bound on a whole character,
/// and `None` where nothing but white space is left.
pub(crate) fn bounded_wire_text(text: &str) -> Option<ApprovalScope> {
    let without_nul = text.replace('\0', "");
    let bounded = cut_to_code_points(&without_nul, FILE_PATH_MAX_LEN);
    if bounded.chars().all(is_ecmascript_whitespace) {
        return None;
    }
    Some(
        ApprovalScope::new(bounded.to_owned())
            .expect("text with no NUL, cut to the cap and not blank is a scope"),
    )
}

/// A provider safety prompt or an explicit tool decision requires a fresh check.
pub(crate) fn allows_replay(ask: &ProviderPermissionAsk) -> bool {
    !ask.is_provider_flagged
        && !ask.is_asked_by_rule
        && ask.mcp_tool.as_ref().is_none_or(McpToolAsk::can_remember)
}

// The target the card names in a line: the command or input whole, the files one per line, a
// search's pattern and its folder on the next line, the address reached or the tool.
fn target_text_of(action: &ProviderAskAction) -> Cow<'_, str> {
    match action.targets().as_slice() {
        [only] => Cow::Borrowed(*only),
        targets => Cow::Owned(targets.join("\n")),
    }
}
