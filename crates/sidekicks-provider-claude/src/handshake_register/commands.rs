//! One command list per Claude Code process. Keep its rich rows through names-only
//! handshakes and replace them on every complete reload or discovery push.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use serde_json::json;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandBindingGroup, ProviderCommandDeclaration,
    ProviderCommandEntry, ProviderPromptInvocation,
};
use sidekicks_contracts::provider::driver::length_limits::{
    PROVIDER_COMMAND_DESCRIPTION_MAX_LEN, PROVIDER_COMMAND_NAME_MAX_LEN,
    PROVIDER_DECLARED_TOKEN_MAX_LEN, PROVIDER_MCP_SERVER_NAME_MAX_LEN,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::{ComposedText, FreeFormText, is_ecmascript_whitespace};
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::session::answered_commands::{ClaudeAnsweredCommand, read_claude_answered_command};
use crate::session::errors::{ClaudeSessionError, ClaudeSessionUnavailableReason};
use crate::session::state::LiveClaudeSession;
use crate::spawn::launch::initialize_reply::{
    ClaudeCommandDetails, ClaudeCommandRows, ClaudeListedCommand,
};

// The scope a command Claude Code runs only in its own terminal screen is listed with.
const TERMINAL_COMMAND_SCOPE: &str = "terminal";

// The end of the name Claude Code lists a tool server's prompt under, as `server:prompt (MCP)`.
const CLAUDE_PROMPT_NAME_SUFFIX: &str = " (MCP)";

// Which kind of entry a listed name becomes; a prompt names the server that publishes it.
#[derive(Clone, Copy)]
enum ClaudeCommandKind<'a> {
    Command,
    Skill,
    Prompt { server: &'a str },
}

/// Shared by the live session and its reader, even when a resume keeps the conversation id.
#[derive(Default)]
pub(crate) struct ClaudeCommands {
    current: Mutex<CommandList>,
}

#[derive(Default)]
struct CommandList {
    rows: Option<ClaudeCommandRows>,
    skills: Vec<String>,
    terminal: HashSet<String>,
    // A discovery push can arrive before the launch finishes installing the session.
    replaced: bool,
}

impl ClaudeCommands {
    /// Initialize once. An early handshake still decides membership and a push wins outright.
    pub(crate) fn initialize(&self, commands: Option<ClaudeCommandRows>) {
        let mut held = lock(&self.current);
        if held.replaced && held.rows.is_some() {
            return;
        }
        if let Some(mut rich) = commands {
            // An unreadable push may have preceded the initialize reply.
            rich.complete &= !held.replaced;
            held.rows = Some(match held.rows.take() {
                Some(names) => attach_details(names.entries, rich),
                None => rich,
            });
        }
    }

    /// A reload or discovery push replaces the whole list. Keep only the live subsets
    /// whose names still exist. A wholly unreadable list cannot prove absence.
    pub(crate) fn replace(&self, commands: ClaudeCommandRows) {
        let mut held = lock(&self.current);
        held.replaced = true;
        if !commands.complete && commands.entries.is_empty() {
            if let Some(rows) = &mut held.rows {
                rows.complete = false;
            }
            return;
        }
        let names: HashMap<_, _> = commands
            .entries
            .iter()
            .map(|command| (&command.name, command))
            .collect();
        // A project command replacing a builtin does not inherit its terminal restriction.
        // A names-only update cannot establish that change of ownership.
        held.skills.retain(|name| names.contains_key(name));
        held.terminal.retain(|name| names.contains_key(name));
        if let Some(previous) = held.rows.take() {
            for old in previous.entries {
                if old.builtin() && names.get(&old.name).is_some_and(|row| is_custom(row)) {
                    held.terminal.remove(&old.name);
                }
            }
        }
        held.rows = Some(commands);
    }

    /// Keep metadata only for exact names in the new list. An omitted terminal subset on
    /// a fresh slash list means that none of those commands are terminal-only.
    pub(crate) fn observe(
        &self,
        slash: Option<&[String]>,
        skills: Option<&[String]>,
        terminal: Option<&[String]>,
    ) {
        let mut held = lock(&self.current);
        if let Some(slash) = slash {
            let mut seen = HashSet::new();
            let names: Vec<_> = slash
                .iter()
                .filter(|name| seen.insert(*name))
                .map(|name| ClaudeListedCommand {
                    name: name.clone(),
                    details: None,
                })
                .collect();
            let rich = held.rows.take().unwrap_or_default();
            held.rows = Some(attach_details(names, rich));
            held.skills.retain(|name| seen.contains(name));
        }
        if slash.is_some() || terminal.is_some() {
            held.terminal = terminal.into_iter().flatten().cloned().collect();
        }
        if let Some(skills) = skills {
            skills.clone_into(&mut held.skills);
        }
    }

    /// Only a rich declaration can authorize an app-requested builtin.
    pub(crate) fn builtin(&self, name: &str) -> bool {
        let held = lock(&self.current);
        !held.terminal.contains(name) && held.exact(name).is_some_and(ClaudeListedCommand::builtin)
    }

    /// Resolve the original spelling anew on every use, including just before writing stdin.
    /// Exact project commands and skills take precedence over another command's aliases.
    pub(crate) fn answered_command(
        &self,
        typed: &str,
        styles: &[String],
    ) -> Result<Option<ClaudeAnsweredCommand>, &'static str> {
        let (name, arguments) = typed
            .split_once(is_ecmascript_whitespace)
            .unwrap_or((typed, ""));
        let held = lock(&self.current);
        let word = match held.typed_command(name)? {
            Some(row) if is_custom(row) => return Ok(None),
            Some(row) => row.name.as_str(),
            None if held.skills.iter().any(|skill| skill == name) => return Ok(None),
            // Only a complete declaration can withdraw the protected /config alias.
            None if name == "settings" && held.rows.as_ref().is_some_and(|rows| rows.complete) => {
                return Ok(None);
            }
            None => name,
        };
        match word {
            "clear" | "reset" | "new" => Err("Start a new session instead of resetting this one."),
            "goal" | "voice" => Err("Use the session control for this command."),
            _ => Ok(read_claude_answered_command(word, arguments, styles)),
        }
    }

    /// Reject a stale alias that now invokes a session-only operation, even on a held write.
    pub(crate) fn typed_refusal(&self, typed: &str, styles: &[String]) -> Option<&'static str> {
        match self.answered_command(typed, styles) {
            Ok(None) => None,
            Ok(Some(_)) => Some("Use the session control for this setting."),
            Err(reason) => Some(reason),
        }
    }

    /// Settings can ask a local command for choices, including an unlisted
    /// advisor. Never invoke a project override, an alias, or a terminal-only
    /// command. Return whether Claude lists the eligible builtin.
    pub(crate) fn local_command(&self, name: &str) -> Option<bool> {
        let held = lock(&self.current);
        if held.terminal.contains(name) {
            return None;
        }
        if let Some(row) = held.exact(name) {
            return row.builtin().then_some(true);
        }
        let rows = held.rows.as_ref()?;
        if !rows.complete || name != "advisor" {
            return None;
        }
        let shadowed = held.skills.iter().any(|skill| skill == name)
            || held.alias_targets(name).next().is_some();
        (!shadowed).then_some(false)
    }

    /// A bare name cannot prove that a custom command shadows a built-in reset alias.
    pub(crate) fn custom(&self, name: &str) -> bool {
        let held = lock(&self.current);
        !held.terminal.contains(name)
            && match held.exact(name) {
                Some(row) => is_custom(row),
                None => held.skills.iter().any(|skill| skill == name),
            }
    }

    fn entries(
        &self,
        session_id: SessionId,
        binding: &ProviderCommandBinding,
    ) -> Vec<ProviderCommandEntry> {
        let held = lock(&self.current);
        let scope = FreeFormText::new(TERMINAL_COMMAND_SCOPE.to_owned())
            .expect("the terminal scope is a short word");
        let mut entries = command_entries(
            session_id,
            binding,
            held.rows
                .as_ref()
                .map_or_default(|rows| rows.entries.as_slice()),
            |name| held.terminal.contains(name).then_some(&scope),
        );
        entries.extend(held.skills.iter().filter_map(|name| {
            if is_private_command(name, held.exact(name)) {
                return None;
            }
            compose_command_entry(
                session_id,
                binding,
                ClaudeCommandKind::Skill,
                held.terminal.contains(name).then_some(&scope),
                name,
                None,
            )
        }));
        entries
    }
}

impl CommandList {
    fn typed_command(&self, name: &str) -> Result<Option<&ClaudeListedCommand>, &'static str> {
        let check = |name: &str, row: Option<&ClaudeListedCommand>| {
            if self.terminal.contains(name) {
                Err("Run this command in the Claude Code terminal.")
            } else if is_private_command(name, row) {
                Err("Claude Code reserves this command for internal use.")
            } else {
                Ok(())
            }
        };
        let exact = self.exact(name);
        check(name, exact)?;
        if exact.is_some() || self.skills.iter().any(|skill| skill == name) {
            return Ok(exact);
        }
        let mut target = None;
        for row in self.alias_targets(name) {
            check(&row.name, Some(row))?;
            target.get_or_insert(row);
        }
        Ok(target)
    }

    fn exact(&self, name: &str) -> Option<&ClaudeListedCommand> {
        self.rows
            .as_ref()?
            .entries
            .iter()
            .find(|row| row.name == name)
    }

    fn alias_targets<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a ClaudeListedCommand> {
        self.rows
            .iter()
            .flat_map(|rows| &rows.entries)
            .filter(move |row| {
                row.details
                    .as_ref()
                    .and_then(|details| details.aliases.as_ref())
                    .is_some_and(|aliases| aliases.iter().any(|alias| alias == name))
            })
    }
}

fn is_custom(row: &ClaudeListedCommand) -> bool {
    row.details.is_some() && !row.builtin()
}

// A names-only update can still prove the absence of an alias only when the
// exact names match those of the complete rich declaration.
fn attach_details(
    mut entries: Vec<ClaudeListedCommand>,
    rich: ClaudeCommandRows,
) -> ClaudeCommandRows {
    let mut details: HashMap<_, _> = rich
        .entries
        .into_iter()
        .filter_map(|row| Some((row.name, row.details?)))
        .collect();
    let mut complete = rich.complete && entries.len() == details.len();
    for row in &mut entries {
        row.details = details.remove(&row.name);
        complete &= row.details.is_some();
    }
    ClaudeCommandRows { entries, complete }
}

impl LiveClaudeSession {
    /// The current process's commands. Refuse a different registered payer, since neither
    /// account may silently win.
    pub(crate) fn command_group(
        &self,
        run_id: Option<RunId>,
        registered: Option<&ProviderAccountId>,
    ) -> Result<ProviderCommandBindingGroup, ClaudeSessionError> {
        let provider_account_id = self.admitted_provider_account_id();
        if let Some(registered) = registered
            && *registered != provider_account_id
        {
            return Err(ClaudeSessionError::Unavailable {
                reason: ClaudeSessionUnavailableReason::ProviderAccountAmbiguous,
                detail: Some(format!(
                    "The session was admitted against provider account {} while the daemon's account \
                     registry reports {}.",
                    provider_account_id.as_str(),
                    registered.as_str()
                )),
                session_id: Some(self.session_id),
                run_id: None,
            });
        }
        let binding = ProviderCommandBinding {
            provider_name: DESCRIPTOR.provider_id(),
            provider_account_id,
        };
        Ok(ProviderCommandBindingGroup {
            run_id,
            entries: self.commands.entries(self.session_id, &binding),
            binding,
        })
    }
}

/// Commands and tool server prompts from the same rows, live or at rest.
pub(crate) fn command_entries<'scope>(
    session_id: SessionId,
    binding: &ProviderCommandBinding,
    rows: &[ClaudeListedCommand],
    scope: impl Fn(&str) -> Option<&'scope FreeFormText<PROVIDER_DECLARED_TOKEN_MAX_LEN>>,
) -> Vec<ProviderCommandEntry> {
    rows.iter()
        .filter(|row| !is_private_command(&row.name, Some(row)))
        .filter_map(|row| {
            let (kind, name) = match read_prompt_name(&row.name) {
                Some((server, prompt)) => (ClaudeCommandKind::Prompt { server }, prompt),
                None => (ClaudeCommandKind::Command, row.name.as_str()),
            };
            compose_command_entry(
                session_id,
                binding,
                kind,
                scope(&row.name),
                name,
                row.details.as_ref(),
            )
        })
        .collect()
}

// Private workflow entry points exist in Claude's builtin list. A project can use
// the same spelling for its own command.
fn is_private_command(name: &str, row: Option<&ClaudeListedCommand>) -> bool {
    DESCRIPTOR.command_routes.contains(&(
        name,
        sidekicks_contracts::provider::settings::ProviderCommandRoute::Unavailable,
    )) && !row.is_some_and(is_custom)
}

// The server and prompt of a name Claude Code lists as `server:prompt (MCP)`; `None` for any other.
fn read_prompt_name(name: &str) -> Option<(&str, &str)> {
    let (server, prompt) = name
        .strip_suffix(CLAUDE_PROMPT_NAME_SUFFIX)?
        .split_once(':')?;
    (!server.is_empty() && !prompt.is_empty()).then_some((server, prompt))
}

// One entry, each field bounded by the entry's own checked text, since what the provider supplies
// may be blank, hold a NUL or run over the cap. A refused name or server drops the entry alone, so
// one bad row cannot empty the palette; a refused description or hint reads absent, the entry
// kept. Each refusal is recorded.
fn compose_command_entry(
    session_id: SessionId,
    binding: &ProviderCommandBinding,
    kind: ClaudeCommandKind<'_>,
    scope: Option<&FreeFormText<PROVIDER_DECLARED_TOKEN_MAX_LEN>>,
    name: &str,
    details: Option<&ClaudeCommandDetails>,
) -> Option<ProviderCommandEntry> {
    let rejected = |field: &'static str, value: Option<&str>| {
        report_rejected_entry(
            session_id,
            binding,
            kind,
            scope.is_some(),
            field,
            name,
            value,
        );
    };
    let Ok(checked_name) = FreeFormText::<PROVIDER_COMMAND_NAME_MAX_LEN>::new(name.to_owned())
    else {
        rejected("name", None);
        return None;
    };
    let optional = |field: &'static str, text: Option<&str>| {
        let text = text?;
        let checked = FreeFormText::<PROVIDER_COMMAND_DESCRIPTION_MAX_LEN>::new(text.to_owned());
        if checked.is_err() {
            rejected(field, Some(text));
        }
        checked.ok()
    };
    let description = optional(
        "description",
        details.and_then(|row| row.description.as_deref()),
    );
    let argument_hint = optional(
        "argumentHint",
        details.and_then(|row| row.argument_hint.as_deref()),
    );
    let binding = binding.clone();
    let scope = scope.cloned();
    Some(match kind {
        ClaudeCommandKind::Command => ProviderCommandEntry::Command {
            declaration: details.map(|row| ProviderCommandDeclaration {
                builtin: row.builtin,
                aliases: row.aliases.as_ref().map(|names| {
                    names
                        .iter()
                        .filter_map(|name| {
                            let checked = FreeFormText::new(name.clone());
                            if checked.is_err() {
                                rejected("alias", Some(name));
                            }
                            checked.ok()
                        })
                        .collect()
                }),
            }),
            name: checked_name,
            description,
            argument_hint,
            scope,
            enabled: None,
            binding,
            server: None,
            title: None,
        },
        ClaudeCommandKind::Skill => ProviderCommandEntry::Skill {
            name: checked_name,
            description,
            argument_hint,
            scope,
            enabled: None,
            binding,
            server: None,
            title: None,
        },
        ClaudeCommandKind::Prompt { server } => {
            let Ok(server) =
                FreeFormText::<PROVIDER_MCP_SERVER_NAME_MAX_LEN>::new(server.to_owned())
            else {
                rejected("server", Some(server));
                return None;
            };
            ProviderCommandEntry::Prompt {
                invocation: ProviderPromptInvocation::Insert {
                    text: ComposedText::new(format!("/{}:{name}", server.as_str()))?,
                    origin: None,
                },
                arguments: Vec::new(),
                name: checked_name,
                description,
                argument_hint,
                scope,
                enabled: None,
                binding,
                server,
                title: None,
            }
        }
    })
}

// Records a field the entry's bounds refuse, and whether the entry was dropped for it: the field
// and the lengths in code points of the name and of the refused value, never the untrusted text.
fn report_rejected_entry(
    session_id: SessionId,
    binding: &ProviderCommandBinding,
    kind: ClaudeCommandKind<'_>,
    is_terminal: bool,
    field: &'static str,
    name: &str,
    value: Option<&str>,
) {
    let entry_kind = match kind {
        ClaudeCommandKind::Command => "command",
        ClaudeCommandKind::Skill => "skill",
        ClaudeCommandKind::Prompt { .. } => "prompt",
    };
    let is_dropped = matches!(field, "name" | "server");
    let disposition_reason = if is_dropped {
        "the provider published a command, skill or prompt entry the contract's own bounds \
         refuse; it is dropped from this reply and its siblings are unaffected"
    } else {
        "the provider published a command, skill or prompt field the contract's own bounds \
         refuse; the entry is kept and the field reads absent"
    };
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: Some(binding.provider_account_id.clone()),
        kind: DriverDiagnosticKind::ProviderCommandEntryRejected,
        raw_wire_type: None,
        disposition_reason: disposition_reason.to_owned(),
        details: [
            ("sessionId", json!(session_id)),
            ("entryKind", json!(entry_kind)),
            (
                "entryScope",
                json!(is_terminal.then_some(TERMINAL_COMMAND_SCOPE)),
            ),
            ("rejectedField", json!(field)),
            ("dropped", json!(is_dropped)),
            ("nameLength", json!(name.chars().count())),
            (
                "rejectedValueLength",
                json!(value.map(|value| value.chars().count())),
            ),
        ]
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value))
        .collect(),
    });
}
