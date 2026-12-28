//! A rule in Codex's rule language: the lines the daemon writes for one, and its subject as a rule
//! file reads it back.

use sidekicks_contracts::approval::RememberedRuleSense;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_policy::destructive_git::covers_destructive_git;

use super::CodexRulesError;

// A host's rule covers both protocols a fetch takes.
const CODEX_NETWORK_RULE_PROTOCOLS: [&str; 2] = ["https", "http"];

/// Read a command as its quoted words and a host exactly as written.
pub(super) fn normalize_rule_subject(
    rule: &ProviderAskRule,
) -> Result<ProviderAskRule, CodexRulesError> {
    let subject = match rule.action {
        ToolCallActionKind::Command => {
            let words = shlex::split(&rule.subject).ok_or(CodexRulesError::EmptyPattern(None))?;
            shlex::try_join(words.iter().map(String::as_str))
                .map_err(|error| CodexRulesError::EmptyPattern(Some(error)))?
        }
        ToolCallActionKind::Network => rule.subject.clone(),
        ToolCallActionKind::CommandInput
        | ToolCallActionKind::FileChange
        | ToolCallActionKind::FileRead
        | ToolCallActionKind::Search
        | ToolCallActionKind::Tool => {
            return Err(CodexRulesError::UnkeptKind(rule.action.into()));
        }
    };
    Ok(ProviderAskRule {
        subject,
        ..rule.clone()
    })
}

/// The lines one rule is in Codex's rule language, each word written as a JSON string, which
/// Codex's Starlark lexer reads back unchanged: a command's words as a prefix, none for one that
/// would also cover a destructive git command, and a host's for each protocol. Fails for a command
/// with no words or a kind no rule file keeps.
pub(super) fn compose_rule_lines(rule: &ProviderAskRule) -> Result<Vec<String>, CodexRulesError> {
    match rule.action {
        ToolCallActionKind::Command => {
            if covers_destructive_git(rule) {
                return Ok(Vec::new());
            }
            let words: Vec<String> = shlex::split(&rule.subject)
                .ok_or(CodexRulesError::EmptyPattern(None))?
                .iter()
                .map(|word| write_rule_string(word))
                .collect();
            if words.is_empty() || rule.subject.chars().all(is_ecmascript_whitespace) {
                return Err(CodexRulesError::EmptyPattern(None));
            }
            let decision = match rule.sense {
                RememberedRuleSense::Allow => "allow",
                RememberedRuleSense::Block => "forbidden",
            };
            Ok(vec![format!(
                "prefix_rule(pattern=[{}], decision=\"{decision}\")",
                words.join(", ")
            )])
        }
        ToolCallActionKind::Network => {
            let decision = match rule.sense {
                RememberedRuleSense::Allow => "allow",
                RememberedRuleSense::Block => "deny",
            };
            let host = write_rule_string(&rule.subject);
            Ok(CODEX_NETWORK_RULE_PROTOCOLS
                .iter()
                .map(|protocol| {
                    format!(
                        "network_rule(host={host}, \
                         protocol=\"{protocol}\", decision=\"{decision}\")"
                    )
                })
                .collect())
        }
        ToolCallActionKind::CommandInput
        | ToolCallActionKind::FileChange
        | ToolCallActionKind::FileRead
        | ToolCallActionKind::Search
        | ToolCallActionKind::Tool => Err(CodexRulesError::UnkeptKind(rule.action.into())),
    }
}

fn write_rule_string(text: &str) -> String {
    serde_json::to_string(text).expect("a string always serializes")
}
