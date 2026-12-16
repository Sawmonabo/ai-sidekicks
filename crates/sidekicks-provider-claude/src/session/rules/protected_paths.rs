//! Claude Code's file tool denies and sandbox denies, as reported by the running command.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::session::transport::control::ClaudeSettingsReply;

pub(super) const PATH_RULE_TOOLS: [&str; 2] = ["Read", "Edit"];

#[derive(Serialize, Deserialize)]
pub(super) struct SandboxDeny {
    pub(super) source: String,
    pub(super) list: String,
    pub(super) pattern: String,
}

pub(super) fn sandbox_denies(settings: &ClaudeSettingsReply) -> Vec<SandboxDeny> {
    let mut paths = Vec::new();
    for row in settings
        .sources
        .as_ref()
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(source) = row.get("source").and_then(Value::as_str) else {
            continue;
        };
        for list in ["denyRead", "denyWrite"] {
            let Some(entries) = row["settings"]["sandbox"]["filesystem"][list].as_array() else {
                continue;
            };
            for pattern in entries.iter().filter_map(Value::as_str) {
                paths.push(SandboxDeny {
                    source: source.to_owned(),
                    list: list.to_owned(),
                    pattern: pattern.to_owned(),
                });
            }
        }
    }
    paths
}

pub(super) fn deny_pattern(rule: &str) -> Option<&str> {
    PATH_RULE_TOOLS.into_iter().find_map(|tool| {
        if tool == rule {
            Some(rule)
        } else {
            rule.strip_prefix(tool)?
                .strip_prefix('(')?
                .strip_suffix(')')
        }
    })
}
