//! User servers go through Codex's versioned writes, project files through guarded edits,
//! and private project bindings stay in the daemon's store.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::write::{
    ENTRY_SWITCH_MEMBER, McpServerEntry, McpServerObserved, McpServerObservedEntry, McpServerWrite,
    McpServerWriteOutcome, McpServerWriteRefusal, McpWriteFailureWords,
    provider_words_without_values,
};

use crate::app_server_protocol::{
    CONFIG_BATCH_WRITE_METHOD, CONFIG_MCP_SERVER_RELOAD_METHOD, ConfigBatchWriteParams, ConfigEdit,
    MergeStrategy,
};
use crate::config_read::{
    CODEX_INTERNAL_ERROR_CODE, CONFIG_VALIDATION_ERROR_CODE, config_write_error_code,
};
use crate::lifecycle::CodexDriver;
use crate::mcp::config::compose::before_members;
use crate::mcp::config::distribution::ProjectRequest;
use crate::mcp::config::observe::observe_codex_mcp_server;
use crate::mcp::config::project_file::CodexProjectServerEdit;
use crate::service::registry::personal_folder::read::{PersonalFolder, PersonalFolderRead};
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::session::errors::CodexError;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};

/// Codex's code for a write whose expected version is no longer the config's.
const CONFIG_VERSION_CONFLICT_CODE: &str = "configVersionConflict";

/// The batch write's statuses for a write that landed.
const LANDED_WRITE_STATUSES: [&str; 2] = ["ok", "okOverridden"];

/// Shown when an edit landed but no reload result is available.
pub(super) const RELOAD_UNANSWERED_WORDS: &str = "Couldn't confirm that Codex reloaded the change";

/// The words for a switch of a binding whose switch Codex's config does not keep.
const NO_SWITCH_WORDS: &str = "Codex's config keeps no switch for this server.";

/// The batch write's reply, by the status it names.
#[derive(Deserialize)]
struct BatchWriteReply {
    /// Whether the write landed as written or under an override.
    status: String,
}

/// If settlement later verifies the write, it must still report the skipped reload.
pub(super) fn unconfirmed() -> McpServerWriteOutcome {
    McpServerWriteOutcome::Unknown {
        reload_failure: Some(RELOAD_UNANSWERED_WORDS.to_owned()),
    }
}

impl CodexDriver {
    /// What Codex's config holds for `binding`, read on the service on the person's own Codex
    /// folder at the binding's folder. Fails as the service's start or the config read fails.
    pub(crate) async fn observe_mcp_server(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<McpServerObserved, CodexError> {
        if matches!(binding, McpServerBindingRef::Local { .. }) {
            return self
                .ports
                .private_mcp_servers
                .require_port()
                .map_err(|error| CodexError::Driver(DriverError::Internal(Box::new(error))))?
                .observe(binding)
                .await
                .map_err(CodexError::Driver);
        }
        let guest = self
            .registry
            .mcp_guest(binding, None)
            .await
            .map_err(CodexError::Driver)?;
        let cwd = self.mcp_folder(binding, guest.as_ref());
        let mut selected = self.registry.select_personal_folder(guest.as_ref()).await?;
        let selection = if matches!(binding, McpServerBindingRef::User { .. }) {
            Some(selected.selection(&self.registry, guest.as_deref()).await?)
        } else {
            None
        };
        let held = self
            .registry
            .hold_selected_personal_service(guest.as_ref(), PersonalFolderRead::Config, &selected)
            .await?;
        let service = held.service();
        let mut observed = observe_codex_mcp_server(
            &*service.connection()?,
            binding,
            &cwd,
            Some(service.dependencies()),
        )
        .await?;
        if let Some(selection) = selection {
            selected.verify(service, PersonalFolderRead::Config).await?;
            observed.selection = Some(selection);
        }
        Ok(observed)
    }

    /// Writes `write` against `before` on the service on the person's own Codex folder; a service
    /// that cannot be started or reached refuses it in the provider's words.
    pub(crate) async fn write_mcp_server(
        &self,
        write: &McpServerWrite,
        before: &McpServerObserved,
    ) -> McpServerWriteOutcome {
        let binding = match write {
            McpServerWrite::Upsert { binding, .. } | McpServerWrite::Remove { binding } => {
                binding.binding()
            }
            McpServerWrite::SetEnabled { binding, .. } => binding.clone(),
        };
        if matches!(binding, McpServerBindingRef::Local { .. }) {
            return match self.ports.private_mcp_servers.require_port() {
                Ok(store) => store.write(write, before).await,
                Err(error) => McpServerWriteOutcome::refused_in_words(&error.to_string()),
            };
        }
        let guest = match self.registry.mcp_guest(&binding, None).await {
            Ok(guest) => guest,
            Err(error) => return McpServerWriteOutcome::refused_in_words(&error.to_string()),
        };
        let cwd = self.mcp_folder(&binding, guest.as_ref());
        let executed = async {
            let mut selected = self.registry.select_personal_folder(guest.as_ref()).await?;
            if matches!(binding, McpServerBindingRef::User { .. })
                && (before.config_version.is_none()
                    || before.selection
                        != Some(selected.selection(&self.registry, guest.as_deref()).await?))
            {
                return Ok(McpServerWriteOutcome::Refused(
                    McpServerWriteRefusal::ConfigFileChanged,
                ));
            }
            let held = self
                .registry
                .hold_selected_personal_service(
                    guest.as_ref(),
                    PersonalFolderRead::Write,
                    &selected,
                )
                .await?;
            let service = held.service();
            let connection = service.connection()?;
            if matches!(binding, McpServerBindingRef::User { .. }) {
                selected.verify(service, PersonalFolderRead::Write).await?;
                match write_user_server(&connection, write, before, &cwd).await {
                    Ok(()) => {
                        return Ok(confirm_and_reload(
                            &connection,
                            &binding,
                            write,
                            before,
                            &cwd,
                            Confirmation::User(service, &mut selected),
                        )
                        .await);
                    }
                    Err(outcome) => return Ok(outcome),
                }
            }
            Ok::<_, CodexError>(
                write_codex_mcp_server(
                    &connection,
                    &binding,
                    write,
                    before,
                    &cwd,
                    service.dependencies(),
                )
                .await,
            )
        }
        .await;
        executed.unwrap_or_else(|error| McpServerWriteOutcome::refused_in_words(&error.to_string()))
    }
}

/// Apply one edit at the observed version. Only a confirmed read in that scope can reload.
async fn write_codex_mcp_server(
    connection: &CodexAppServerConnection,
    binding: &McpServerBindingRef,
    write: &McpServerWrite,
    before: &McpServerObserved,
    cwd: &Path,
    services: &CodexServiceDependencies,
) -> McpServerWriteOutcome {
    match binding {
        McpServerBindingRef::Project { .. } => {
            let Some(version) = before.config_version.clone() else {
                return McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileChanged);
            };
            let current = observe_codex_mcp_server(connection, binding, cwd, Some(services)).await;
            match current {
                Ok(row)
                    if row.entry == before.entry
                        && row.selection == before.selection
                        && row.config_version == before.config_version => {}
                Ok(_) => {
                    return McpServerWriteOutcome::Refused(
                        McpServerWriteRefusal::ConfigFileChanged,
                    );
                }
                Err(error) => return McpServerWriteOutcome::refused_in_words(&error.to_string()),
            }
            let edit = match write {
                McpServerWrite::Upsert { entry, .. } => CodexProjectServerEdit::Set(
                    member_differences(&before_members(&before.entry), entry.members()),
                ),
                McpServerWrite::Remove { .. } => CodexProjectServerEdit::Remove,
                McpServerWrite::SetEnabled { is_enabled, .. } => {
                    CodexProjectServerEdit::Set(vec![(
                        ENTRY_SWITCH_MEMBER.to_owned(),
                        Some(Value::Bool(*is_enabled)),
                    )])
                }
            };
            let published = match ProjectRequest::publish(services, binding, version, edit).await {
                Ok(version) => version,
                Err(outcome) => return outcome,
            };
            confirm_and_reload(
                connection,
                binding,
                write,
                before,
                cwd,
                Confirmation::Project(services, published),
            )
            .await
        }
        McpServerBindingRef::User { .. } => unreachable!("user writes check their selected home"),
        McpServerBindingRef::Local { .. } => unreachable!("private writes go to the daemon"),
        McpServerBindingRef::Plugin { .. }
        | McpServerBindingRef::Connector { .. }
        | McpServerBindingRef::Managed { .. } => {
            McpServerWriteOutcome::Refused(McpServerWriteRefusal::Provider {
                words: McpWriteFailureWords::service(NO_SWITCH_WORDS),
            })
        }
    }
}

async fn write_user_server(
    connection: &CodexAppServerConnection,
    write: &McpServerWrite,
    before: &McpServerObserved,
    cwd: &Path,
) -> Result<(), McpServerWriteOutcome> {
    let (binding, edits) = match write {
        McpServerWrite::Upsert { binding, entry } => {
            let before_entry = before_members(&before.entry);
            let binding = binding.binding();
            let server = binding.server_name();
            let edits = if before_entry.is_empty() {
                vec![(
                    server_key_path(server),
                    Value::Object(entry.members().clone()),
                )]
            } else {
                member_differences(&before_entry, entry.members())
                    .into_iter()
                    .map(|(member, value)| {
                        (
                            member_key_path(server, &member),
                            value.unwrap_or(Value::Null),
                        )
                    })
                    .collect()
            };
            (binding, edits)
        }
        McpServerWrite::Remove { binding } => {
            let binding = binding.binding();
            let path = server_key_path(binding.server_name());
            (binding, vec![(path, Value::Null)])
        }
        McpServerWrite::SetEnabled {
            binding,
            is_enabled,
        } => {
            let path = member_key_path(binding.server_name(), ENTRY_SWITCH_MEMBER);
            (binding.clone(), vec![(path, Value::Bool(*is_enabled))])
        }
    };
    write_user_file(connection, edits, &binding, before, cwd).await
}

enum Confirmation<'a> {
    User(&'a CodexService, &'a mut PersonalFolder),
    Project(&'a CodexServiceDependencies, String),
}

async fn confirm_and_reload(
    connection: &CodexAppServerConnection,
    binding: &McpServerBindingRef,
    write: &McpServerWrite,
    before: &McpServerObserved,
    cwd: &Path,
    confirmation: Confirmation<'_>,
) -> McpServerWriteOutcome {
    let expected = match write {
        McpServerWrite::Upsert { entry, .. } => McpServerObservedEntry::Present(entry.clone()),
        McpServerWrite::Remove { .. } => McpServerObservedEntry::Absent,
        McpServerWrite::SetEnabled { is_enabled, .. } => match &before.entry {
            McpServerObservedEntry::Present(entry) => {
                let mut members = entry.members().clone();
                members.insert(ENTRY_SWITCH_MEMBER.to_owned(), Value::Bool(*is_enabled));
                McpServerObservedEntry::Present(McpServerEntry::from_members(members))
            }
            McpServerObservedEntry::Absent | McpServerObservedEntry::Switch(_) => {
                McpServerObservedEntry::Switch(*is_enabled)
            }
        },
    };
    let services = match &confirmation {
        Confirmation::Project(services, _) => Some(*services),
        Confirmation::User(_, _) => None,
    };
    let Ok(row) = observe_codex_mcp_server(connection, binding, cwd, services).await else {
        return unconfirmed();
    };
    let current = match confirmation {
        Confirmation::Project(_, version) => row.config_version.as_ref() == Some(&version),
        Confirmation::User(service, selected) => selected
            .verify(service, PersonalFolderRead::Write)
            .await
            .is_ok(),
    };
    if !current || row.entry != expected {
        return unconfirmed();
    }
    McpServerWriteOutcome::Applied {
        reload_failure: reload_mcp_servers(connection).await,
    }
}

/// Each member `after` sets other than `before` holds it, with its value, then each member
/// `before` holds that `after` lacks, with `None`.
fn member_differences(
    before: &Map<String, Value>,
    after: &Map<String, Value>,
) -> Vec<(String, Option<Value>)> {
    let changed = after
        .iter()
        .filter(|(member, value)| before.get(*member) != Some(*value))
        .map(|(member, value)| (member.clone(), Some(value.clone())));
    let removed = before
        .keys()
        .filter(|member| !after.contains_key(*member))
        .map(|member| (member.clone(), None));
    changed.chain(removed).collect()
}

/// The key path of `server_name`'s entry, the name quoted so a `.` in it stays in the name.
fn server_key_path(server_name: &McpServerName) -> String {
    let escaped = server_name
        .as_str()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("{MCP_SERVERS_KEY}.\"{escaped}\"")
}

/// The key path of `member` in `server_name`'s entry.
fn member_key_path(server_name: &McpServerName, member: &str) -> String {
    format!("{}.{member}", server_key_path(server_name))
}

/// Sends `edits` as one `config/batchWrite` of the user config, each replacing what its key path
/// holds, against `before`'s version. Ends with the outcome for a write that did not surely land.
async fn write_user_file(
    connection: &CodexAppServerConnection,
    edits: Vec<(String, Value)>,
    binding: &McpServerBindingRef,
    before: &McpServerObserved,
    cwd: &Path,
) -> Result<(), McpServerWriteOutcome> {
    let written_members = written_members(&edits, binding.server_name());
    let params = ConfigBatchWriteParams {
        edits: edits
            .into_iter()
            .map(|(key_path, value)| ConfigEdit {
                key_path,
                merge_strategy: MergeStrategy::Replace,
                value,
            })
            .collect(),
        expected_version: before.config_version.clone(),
        file_path: None,
        reload_user_config: None,
    };
    match connection.request(CONFIG_BATCH_WRITE_METHOD, &params).await {
        Ok(reply) => match read_codex_object::<BatchWriteReply>(reply.get()) {
            Some(reply) if LANDED_WRITE_STATUSES.contains(&reply.status.as_str()) => Ok(()),
            // A reply that does not read as a landed write leaves the write's fate unknown.
            Some(_) | None => Err(unconfirmed()),
        },
        Err(error) => {
            Err(
                batch_write_failure(connection, error, binding, &written_members, before, cwd)
                    .await,
            )
        }
    }
}

/// The members of `server_name`'s entry that `edits` set: the key after the entry's own path, or
/// every key of a value written to the entry's path whole.
fn written_members(edits: &[(String, Value)], server_name: &McpServerName) -> Vec<String> {
    let entry_path = server_key_path(server_name);
    edits
        .iter()
        .flat_map(
            |(key_path, value)| match key_path.strip_prefix(&entry_path) {
                Some("") => value
                    .as_object()
                    .map_or_default(|members| members.keys().cloned().collect()),
                Some(member_path) => member_path
                    .strip_prefix('.')
                    .map_or_default(|member| vec![member.to_owned()]),
                None => Vec::new(),
            },
        )
        .collect()
}

/// The outcome of a batch write that failed with `error`, which wrote `written_members` of the
/// binding's entry. A version conflict reads the config once more at `cwd` for the version it
/// holds now; nothing else is sent.
async fn batch_write_failure(
    connection: &CodexAppServerConnection,
    error: CodexError,
    binding: &McpServerBindingRef,
    written_members: &[String],
    before: &McpServerObserved,
    cwd: &Path,
) -> McpServerWriteOutcome {
    if matches!(error, CodexError::Unanswered { .. }) {
        return unconfirmed();
    }
    let CodexError::ProviderRequest { code, message, .. } = &error else {
        return McpServerWriteOutcome::refused_in_words(&error.to_string());
    };
    if *code == CODEX_INTERNAL_ERROR_CODE {
        return unconfirmed();
    }
    let write_error_code = config_write_error_code(&error);
    let words = McpWriteFailureWords::provider(message);
    match write_error_code {
        Some(CONFIG_VERSION_CONFLICT_CODE) => {
            let Some(expected_version) = before.config_version.clone() else {
                return McpServerWriteOutcome::Refused(McpServerWriteRefusal::Provider { words });
            };
            match observe_codex_mcp_server(connection, binding, cwd, None).await {
                Ok(McpServerObserved {
                    config_version: Some(current_version),
                    ..
                }) => McpServerWriteOutcome::Refused(McpServerWriteRefusal::StaleVersion {
                    expected_version,
                    current_version,
                }),
                Ok(_) | Err(_) => {
                    McpServerWriteOutcome::Refused(McpServerWriteRefusal::Provider { words })
                }
            }
        }
        Some(CONFIG_VALIDATION_ERROR_CODE) => McpServerWriteOutcome::Refused(
            if names_entry(message, binding.server_name(), written_members) {
                McpServerWriteRefusal::EntryInvalid { words }
            } else {
                McpServerWriteRefusal::ConfigFileInvalid { words }
            },
        ),
        Some(_) | None => McpServerWriteOutcome::Refused(McpServerWriteRefusal::Provider { words }),
    }
}

/// Whether Codex's validation `message` faults `server_name`'s own entry: it names
/// `mcp_servers.<name>` followed by the closing backtick, or by `.` and one of `written_members`.
/// Codex joins the path's keys with `.` unquoted, so the fault of `docs.v2`'s entry also reads as
/// a path under `docs`; only a member this write set ties it to this entry.
fn names_entry(message: &str, server_name: &McpServerName, written_members: &[String]) -> bool {
    let entry_path = format!("{MCP_SERVERS_KEY}.{}", server_name.as_str());
    message.match_indices(&entry_path).any(|(at, _path)| {
        let rest = &message[at + entry_path.len()..];
        rest.starts_with('`')
            || rest.strip_prefix('.').is_some_and(|member_path| {
                written_members.iter().any(|member| {
                    member_path
                        .strip_prefix(member.as_str())
                        .is_some_and(|after| after.starts_with(['.', '`']))
                })
            })
    })
}

/// Has the service read its MCP servers again; `None` where it did, else why it did not, in
/// Codex's words where it answered with some. Nothing is retried.
async fn reload_mcp_servers(connection: &CodexAppServerConnection) -> Option<String> {
    let error = connection
        .request(CONFIG_MCP_SERVER_RELOAD_METHOD, &())
        .await
        .err()?;
    if let CodexError::ProviderRequest { message, .. } = &error {
        let words = provider_words_without_values(message);
        if !words.trim().is_empty() {
            return Some(words);
        }
        return Some("Couldn't reload the saved change".to_owned());
    }
    Some(RELOAD_UNANSWERED_WORDS.to_owned())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use rstest::rstest;
    use serde_json::{Map, Value, json};
    use sidekicks_contracts::mcp::server::McpWritableBindingRef;
    use sidekicks_provider::driver::mcp_server::write::{
        McpServerEntry, McpServerObserved, McpServerObservedEntry, McpServerWrite,
        McpServerWriteOutcome, McpServerWriteRefusal,
    };

    use super::write_user_server;
    use crate::transport::connection::scripted_service::scripted_connection;

    const HOME: &str = "/home/person";
    const SECRET: &str = "SECRET-STRING";

    /// How long a write and its script run before the test fails instead of hanging.
    const SCRIPT_WAIT: Duration = Duration::from_secs(10);

    // Killed by a retry, a reload after the conflict, and a version not read again.
    #[tokio::test]
    async fn a_version_conflict_answers_both_versions_and_sends_nothing_more() {
        let (connection, mut script, _frames) = scripted_connection();
        let before = observed(json!({ "command": "npx" }));
        let write = McpServerWrite::Remove {
            binding: user_binding("docs"),
        };
        let script_run = async {
            let sent = script.next_sent().await;
            script.send(&refusal(
                &sent,
                -32600,
                "Configuration was modified since last read",
                &json!({ "config_write_error_code": "configVersionConflict" }),
            ));
            let reread = script.next_sent().await;
            assert_eq!(reread["method"], "config/read", "{reread}");
            assert_eq!(reread["params"]["cwd"], HOME, "{reread}");
            script.answer(
                &reread,
                &json!({
                    "config": {}, "origins": {},
                    "layers": [{
                        "name": { "type": "user", "file": format!("{HOME}/.codex/config.toml") },
                        "version": "sha256:new",
                        "config": {},
                    }],
                }),
            );
        };
        let (outcome, ()) = tokio::time::timeout(SCRIPT_WAIT, async {
            tokio::join!(
                write_user_server(&connection, &write, &before, Path::new(HOME)),
                script_run,
            )
        })
        .await
        .expect("the write and its script settle");
        assert_eq!(
            outcome.expect_err("a version conflict refuses the write"),
            McpServerWriteOutcome::Refused(McpServerWriteRefusal::StaleVersion {
                expected_version: "sha256:old".to_owned(),
                current_version: "sha256:new".to_owned(),
            })
        );
        assert!(
            script.sent.try_recv().is_err(),
            "nothing follows the re-read"
        );
    }

    // Killed by a file fault read as the entry's, the entry's read as the file's, a fault under a
    // longer name read as the shorter name's entry, and the raw message. Codex names the faulted
    // key path, unquoted, and no file.
    #[rstest]
    #[case::another_entry("docs.v2", "mcp_servers.other.enabled", true)]
    #[case::the_written_entry("docs.v2", "mcp_servers.docs.v2.enabled", false)]
    #[case::the_written_entry_whole("docs.v2", "mcp_servers.docs.v2", false)]
    #[case::an_entry_whose_name_extends_it("docs", "mcp_servers.docs.v2.enabled", true)]
    #[case::a_member_the_write_did_not_set("docs", "mcp_servers.docs.command", true)]
    #[tokio::test]
    async fn a_fault_outside_the_entry_is_a_file_fault_with_no_value(
        #[case] written_server: &str,
        #[case] faulted_path: &str,
        #[case] is_file_fault: bool,
    ) {
        let (connection, mut script, _frames) = scripted_connection();
        let before = observed(json!({ "command": "npx", "enabled": true }));
        let write = McpServerWrite::SetEnabled {
            binding: user_binding(written_server).binding(),
            is_enabled: false,
        };
        let message = format!(
            "Invalid configuration: invalid type: string \"{SECRET}\", expected a boolean\nin \
             `{faulted_path}`\n"
        );
        let script_run = async {
            let sent = script.next_sent().await;
            assert_eq!(
                edits_by_path(&sent),
                members(Value::Object(Map::from_iter([(
                    format!("mcp_servers.\"{written_server}\".enabled"),
                    Value::Bool(false),
                )])))
            );
            script.send(&refusal(
                &sent,
                -32600,
                &message,
                &json!({ "config_write_error_code": "configValidationError" }),
            ));
        };
        let (outcome, ()) = tokio::join!(
            write_user_server(&connection, &write, &before, Path::new(HOME)),
            script_run,
        );
        let outcome = outcome.expect_err("an invalid configuration refuses the write");
        let (is_refused_as_file_fault, words) =
            if let McpServerWriteOutcome::Refused(McpServerWriteRefusal::ConfigFileInvalid {
                words,
            }) = &outcome
            {
                (true, words)
            } else if let McpServerWriteOutcome::Refused(McpServerWriteRefusal::EntryInvalid {
                words,
            }) = &outcome
            {
                (false, words)
            } else {
                panic!("the fault is refused as the file's or the entry's: {outcome:?}");
            };
        assert_eq!(is_refused_as_file_fault, is_file_fault);
        let detail = words.provider_failure_detail().expect("the server refused");
        assert!(!detail.as_str().contains(SECRET), "{words}");
        assert!(!words.to_string().contains(SECRET), "{words}");
        assert!(script.sent.try_recv().is_err(), "nothing follows a refusal");
    }

    fn user_binding(server_name: &str) -> McpWritableBindingRef {
        serde_json::from_value(json!({
            "scope": "user", "provider": "codex", "serverName": server_name,
        }))
        .expect("the test's binding reads")
    }

    fn members(value: Value) -> Map<String, Value> {
        serde_json::from_value(value).expect("the test's entry is an object")
    }

    fn observed(entry: Value) -> McpServerObserved {
        McpServerObserved {
            entry: McpServerObservedEntry::Present(McpServerEntry::from_json(entry)),
            unconfirmed_reload: None,
            selection: None,
            config_version: Some("sha256:old".to_owned()),
            config_files: vec![format!("{HOME}/.codex/config.toml")],
        }
    }

    fn refusal(sent: &Value, code: i64, message: &str, data: &Value) -> Value {
        json!({
            "jsonrpc": "2.0",
            "id": sent["id"],
            "error": { "code": code, "message": message, "data": data },
        })
    }

    // The batch write's edits by key path, each checked to replace what its path holds.
    fn edits_by_path(sent: &Value) -> Map<String, Value> {
        sent["params"]["edits"]
            .as_array()
            .expect("the write sends its edits")
            .iter()
            .map(|edit| {
                assert_eq!(edit["mergeStrategy"], "replace", "{edit}");
                let path = edit["keyPath"].as_str().expect("an edit names its path");
                (path.to_owned(), edit["value"].clone())
            })
            .collect()
    }
}
