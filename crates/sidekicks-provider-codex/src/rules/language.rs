//! A rule in Codex's rule language: the lines the daemon writes for one, and its subject as a rule
//! file reads it back.

use sidekicks_contracts::approval::RememberedRuleSense;
use sidekicks_contracts::provider::tool_call::ToolCallActionKind;
use sidekicks_contracts::wire::text::is_ecmascript_whitespace;
use sidekicks_policy::ask_rule::ProviderAskRule;
use sidekicks_policy::destructive_git::covers_destructive_git;
use sidekicks_provider::record_readers::is_digits;

use super::CodexRulesError;

// A host's rule covers both protocols a fetch takes.
const CODEX_NETWORK_RULE_PROTOCOLS: [&str; 2] = ["https", "http"];

/// A rule with its subject as a rule file reads back: a command's words joined by one space, a
/// host as Codex keeps it. Fails for a host Codex refuses and a kind no rule file keeps.
pub(super) fn normalize_rule_subject(
    rule: &ProviderAskRule,
) -> Result<ProviderAskRule, CodexRulesError> {
    let subject = match rule.action {
        ToolCallActionKind::Command => {
            let words = shlex::split(&rule.subject).ok_or(CodexRulesError::EmptyPattern)?;
            shlex::try_join(words.iter().map(String::as_str))
                .map_err(|_| CodexRulesError::EmptyPattern)?
        }
        ToolCallActionKind::Network => {
            normalize_network_rule_host(&rule.subject).map_err(CodexRulesError::RefusedHost)?
        }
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
/// with no words, a host Codex refuses and a kind no rule file keeps.
pub(super) fn compose_rule_lines(rule: &ProviderAskRule) -> Result<Vec<String>, CodexRulesError> {
    match rule.action {
        ToolCallActionKind::Command => {
            if covers_destructive_git(rule) {
                return Ok(Vec::new());
            }
            let words: Vec<String> = shlex::split(&rule.subject)
                .ok_or(CodexRulesError::EmptyPattern)?
                .iter()
                .map(|word| write_rule_string(word))
                .collect();
            if words.is_empty() || rule.subject.chars().all(is_ecmascript_whitespace) {
                return Err(CodexRulesError::EmptyPattern);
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
            normalize_network_rule_host(&rule.subject).map_err(CodexRulesError::RefusedHost)?;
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

/// The host as Codex keeps it, or Codex's words for why it refuses it: trimmed, a port and
/// trailing dots dropped, lower-cased, and never empty, a URL, a wildcard or holding whitespace.
pub(super) fn normalize_network_rule_host(raw: &str) -> Result<String, String> {
    let mut host = raw.trim();
    if host.is_empty() {
        return Err("network_rule host cannot be empty".to_owned());
    }
    if host.contains("://") || host.contains(['/', '?', '#']) {
        return Err(
            "network_rule host must be a hostname or IP literal (without scheme or path)"
                .to_owned(),
        );
    }
    if let Some(stripped) = host.strip_prefix('[') {
        let Some((inside, rest)) = stripped.split_once(']') else {
            return Err("network_rule host has an invalid bracketed IPv6 literal".to_owned());
        };
        let has_port = rest.strip_prefix(':').is_some_and(is_digits);
        if !rest.is_empty() && !has_port {
            return Err(format!(
                "network_rule host contains an unsupported suffix: {raw}"
            ));
        }
        host = inside;
    } else if host.matches(':').count() == 1
        && let Some((candidate, port)) = host.rsplit_once(':')
        && !candidate.is_empty()
        && is_digits(port)
    {
        host = candidate;
    }
    let normalized = host.trim_end_matches('.').trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("network_rule host cannot be empty".to_owned());
    }
    if normalized.contains('*') {
        return Err(
            "network_rule host must be a specific host; wildcards are not allowed".to_owned(),
        );
    }
    if normalized.chars().any(char::is_whitespace) {
        return Err("network_rule host cannot contain whitespace".to_owned());
    }
    Ok(normalized)
}
