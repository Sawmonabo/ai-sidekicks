//! The write of one tool-server declaration to a provider's own config, and what the provider holds
//! for the binding before and after it.

use std::fmt;
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::inventory::McpToolOverride;
use sidekicks_contracts::mcp::server::policy::McpKeepOutPolicy;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpWritableBindingRef};
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::redaction::sanitize_failure_reason;

use crate::driver::contract::error::bound_provider_words;
use crate::driver::mcp_server::read::McpServerToolDefaults;

// A double-quoted span, its escaped characters included, or a backtick span, each running to the
// text's end where it is left open.
static QUOTED_SPAN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#""(?:[^"\\]|\\.)*(?:"|\\?$)|`[^`]*(?:`|$)"#).expect("the pattern is a valid regex")
});

/// The word a quoted span of a provider's words is replaced with.
const ELIDED_SPAN: &str = "…";

/// The member of an entry that switches its server, where a provider keeps the switch in the
/// entry; an entry that sets none runs its server.
pub const ENTRY_SWITCH_MEMBER: &str = "enabled";

/// One submitted member of a declaration: its name in the provider's entry, and the value it is
/// set to, `None` removing it.
pub type SubmittedMember = (&'static str, Option<Value>);

/// A declaration's members as the provider holds them, values included. It lives only in memory,
/// and its `Debug` prints the members' names alone, since a value may carry a credential.
#[derive(Clone, PartialEq)]
pub struct McpServerEntry {
    members: Map<String, Value>,
}

/// Provider-specific field names used to keep write-only values during an edit.
pub struct McpSecretMembers {
    /// The map of environment variables.
    pub env: &'static str,
    /// The list of variables inherited from the provider process, where supported.
    pub inherited_env: Option<&'static str>,
    /// The map of HTTP headers.
    pub headers: &'static str,
    /// The original server address.
    pub url: &'static str,
}

/// Original tool settings kept while any override is written into the declaration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpToolBaseline {
    /// The values a clear returns to, in the inventory's terms.
    pub defaults: McpServerToolDefaults,
    /// Only native tool lists and approval settings, preserving absent and empty members.
    pub members: Map<String, Value>,
}

/// The driver's editing rules for native per-tool settings.
pub trait McpNativeToolSettings: Send + Sync {
    /// Captures the original settings, excluding all credentials. An unreadable entry gives none.
    fn mcp_tool_baseline(
        &self,
        binding: &McpServerBindingRef,
        entry: &McpServerEntry,
    ) -> Option<McpToolBaseline>;

    /// Restores the original tool fields, then applies the remaining overrides.
    /// Fails before writing if the result cannot be expressed in the provider's config.
    fn compose_mcp_tool_overrides(
        &self,
        entry: &McpServerEntry,
        baseline: &McpToolBaseline,
        overrides: &[McpToolOverride],
    ) -> Result<McpServerEntry, McpServerWriteRefusal>;
}

/// What the provider's config holds for one binding.
#[derive(Clone, Debug, PartialEq)]
pub enum McpServerObservedEntry {
    /// The config declares no such binding.
    Absent,
    /// The binding's switch, for a binding the daemon only switches.
    Switch(bool),
    /// The binding's declaration.
    Present(McpServerEntry),
}

/// The provider's choice of storage for a binding, independent of the declaration
/// and the file version. Only a keyed digest survives a pending mutation.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum McpConfigSelection {
    /// Private storage addressed entirely by the binding.
    Binding,
    /// A provider fingerprint of a profile, its directory and any project key.
    Profile(String),
    /// A configuration directory the first write can create.
    Folder {
        /// Fingerprint of the installation, selected path and containing directory.
        location: [u8; 32],
        /// Identity of the configuration directory when already present.
        directory: Option<sidekicks_platforms::DirectoryIdentity>,
    },
}

impl fmt::Debug for McpConfigSelection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("McpConfigSelection")
    }
}

/// One observation of a binding in the provider's config, with the version and files a write
/// after it is checked against.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServerObserved {
    /// What the config holds for the binding.
    pub entry: McpServerObservedEntry,
    /// Required before a provider edit and on every observation used to settle it.
    pub selection: Option<McpConfigSelection>,
    /// What recovery should say if it confirms the edit without a reload result.
    /// Absent when this provider and scope need no reload.
    pub unconfirmed_reload: Option<&'static str>,
    /// The version a write expects for this binding, including a guarded project file's
    /// revision where the provider versions only user writes. Absent for unversioned writes.
    pub config_version: Option<String>,
    /// The paths of the config's layers as the provider reports them; empty where it reports none.
    pub config_files: Vec<String>,
}

/// One write to the provider's own config.
#[derive(Clone, Debug, PartialEq)]
pub enum McpServerWrite {
    /// Adds the binding or changes its declaration.
    Upsert {
        /// The binding written.
        binding: McpWritableBindingRef,
        /// The entry the provider holds once the write lands, composed by the driver before it.
        entry: McpServerEntry,
    },
    /// Removes the binding's declaration.
    Remove {
        /// The binding removed.
        binding: McpWritableBindingRef,
    },
    /// Switches the binding on or off where the provider's config switches it.
    SetEnabled {
        /// The binding switched.
        binding: McpServerBindingRef,
        /// Whether it is switched on.
        is_enabled: bool,
    },
}

/// How a write to the provider's config ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerWriteOutcome {
    /// The provider holds the write.
    Applied {
        /// Why the provider's running service did not reload its servers after the write, in
        /// words with no config value; `None` where it reloaded. The write stands either way, and
        /// a service that did not reload reads it at its next start.
        reload_failure: Option<String>,
    },
    /// The provider surely does not hold the write.
    Refused(McpServerWriteRefusal),
    /// The write may or may not have landed, so the binding is observed again to tell.
    Unknown {
        /// Report a withheld reload only if a new observation confirms publication.
        reload_failure: Option<String>,
    },
}

/// A write failure's words, with their source so the service never presents its own diagnostic
/// as the provider's answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpWriteFailureWords {
    text: String,
    is_from_provider: bool,
}

impl McpWriteFailureWords {
    /// A command's error output or a reply's own message, stripped of config values.
    pub fn provider(words: &str) -> Self {
        Self {
            text: provider_words_without_values(words),
            is_from_provider: true,
        }
    }

    /// Keep a public server name, including the provider's quotation marks, only when
    /// the entire refusal is a known sentence containing that exact name and no other data.
    pub fn name_verdict(
        words: &str,
        name: &McpServerName,
        prefix: &'static str,
        suffix: &'static str,
    ) -> Option<Self> {
        let words = words.trim_end_matches(['\r', '\n']);
        let echoed = words.strip_prefix(prefix)?.strip_suffix(suffix)?;
        (echoed == name.as_str() && !echoed.contains(char::is_control)).then(|| Self {
            text: sanitize_failure_reason(words, PROVIDER_FAILURE_DETAIL_MAX_LEN),
            is_from_provider: true,
        })
    }

    /// A failure the driver or service described itself, kept only in the diagnostic.
    pub fn service(words: &str) -> Self {
        Self {
            text: provider_words_without_values(words),
            is_from_provider: false,
        }
    }

    /// The provider's own answer, bounded for the wire. Absent for a local failure or no words.
    pub fn provider_failure_detail(&self) -> Option<FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
        self.is_from_provider
            .then(|| bound_provider_words(&self.text))
            .flatten()
    }
}

impl fmt::Display for McpWriteFailureWords {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.text)
    }
}

/// Why the provider surely does not hold a write.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpServerWriteRefusal {
    /// The provider refused the write or the driver could not make it.
    Provider {
        /// What prevented the write.
        words: McpWriteFailureWords,
    },
    /// The provider identified a policy that refused the server before publication.
    BlockedByPolicy {
        /// The rule the command identified, without assuming which layer set it.
        policy: McpKeepOutPolicy,
        /// The command's answer about the server.
        words: McpWriteFailureWords,
    },
    /// The config's version moved past the one the write expected.
    StaleVersion {
        /// The version the write expected.
        expected_version: String,
        /// The version the provider holds.
        current_version: String,
    },
    /// The provider's config file no longer holds what the daemon last read, so it was left as
    /// it was.
    ConfigFileChanged,
    /// The binding's entry changed after it was observed, so it was left as it was.
    EntryChanged,
    /// Another writer held the config file past the wait for it, or the edit's hold on it ran past
    /// its bound, so nothing was written.
    ConfigFileBusy,
    /// The provider refused the entry the write composed.
    EntryInvalid {
        /// Why the entry was refused.
        words: McpWriteFailureWords,
    },
    /// The config file does not parse, so nothing was written to it.
    ConfigFileInvalid {
        /// Why the file could not be read.
        words: McpWriteFailureWords,
    },
}

impl McpServerWriteOutcome {
    /// A failure the driver described in its own `words`, its quoted values and paths removed.
    pub fn refused_in_words(words: &str) -> Self {
        Self::Refused(McpServerWriteRefusal::Provider {
            words: McpWriteFailureWords::service(words),
        })
    }
}

impl McpServerEntry {
    /// The entry holding `members`, as the provider's config writes them.
    pub fn from_members(members: Map<String, Value>) -> Self {
        Self { members }
    }

    /// The entry's members, values included.
    pub fn members(&self) -> &Map<String, Value> {
        &self.members
    }

    /// Whether the entry runs its server: its `enabled` member, on where it sets none, as an
    /// entry of a provider that keeps no switch in its entries always reads.
    pub fn switch(&self) -> bool {
        self.members
            .get(ENTRY_SWITCH_MEMBER)
            .and_then(Value::as_bool)
            .unwrap_or(true)
    }

    /// The entry a test writes as a JSON object; panics on any other value.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_json(members: Value) -> Self {
        Self::from_members(serde_json::from_value(members).expect("the test's entry is an object"))
    }
}

impl fmt::Debug for McpServerEntry {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("McpServerEntry ")?;
        formatter.debug_set().entries(self.members.keys()).finish()
    }
}

/// `words`, a provider's own words about a write, with every `"…"` and backtick span replaced by
/// `…`, then its credentials and paths redacted, since a provider quotes the values and key paths
/// it refuses. Every [`McpServerWriteRefusal`] word goes through it.
pub fn provider_words_without_values(words: &str) -> String {
    let elided = QUOTED_SPAN.replace_all(words, ELIDED_SPAN);
    sanitize_failure_reason(&elided, PROVIDER_FAILURE_DETAIL_MAX_LEN)
}

/// `member` set to the submitted value, removed where it is cleared (`Some(None)`), and `None`
/// where it is absent. Fails `EntryInvalid` for a value that does not serialize.
pub fn set_member<T: Serialize>(
    member: &'static str,
    value: Option<Option<&T>>,
) -> Result<Option<SubmittedMember>, McpServerWriteRefusal> {
    value
        .map(|value| {
            value
                .map(serde_json::to_value)
                .transpose()
                .map(|value| (member, value))
                .map_err(|failure| McpServerWriteRefusal::EntryInvalid {
                    words: McpWriteFailureWords::service(&format!(
                        "The daemon could not write the server's {member} setting: {failure}"
                    )),
                })
        })
        .transpose()
}

/// Writes `submitted` into `members`: its value set, or the member removed where it is cleared.
pub fn apply_submitted_member(members: &mut Map<String, Value>, (member, value): SubmittedMember) {
    match value {
        Some(value) => members.insert(member.to_owned(), value),
        None => members.remove(member),
    };
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::McpServerEntry;

    /// An entry's `Debug` names its members and prints none of their values.
    #[test]
    fn an_entry_debug_prints_no_value() {
        let members = json!({ "command": "npx", "env": { "GITHUB_TOKEN": "ghp-secret" } });
        let entry = McpServerEntry::from_members(
            serde_json::from_value(members).expect("the test's entry is an object"),
        );
        let printed = format!("{entry:?}");
        assert!(printed.contains("env"));
        assert!(!printed.contains("ghp-secret"));
    }
}
