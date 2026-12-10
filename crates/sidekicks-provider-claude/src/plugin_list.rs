//! Claude Code's own verdict on each plugin installed in the daemon's plugin home, read outside
//! every session: `claude plugin list --json` run on the plugin home, signed in nowhere, its reply
//! read as the bytes Claude Code wrote and each row read for its id and its `errors` alone, so no
//! server entry the list carries, header values included, is ever kept.
//! Each read takes only the answer of a run that began after it asked: a read that arrives while
//! a run is under way waits for it, then shares the next run with every read waiting by then.
//! Budget: one list process at a time, which takes about a quarter second and is ended past 10 s,
//! so a waiting read's worst case is two time bounds, about 20 s, unless a read ahead of it is
//! dropped, which starts a fresh run; the newest answer, one small map of plugin ids, is kept until
//! the next run replaces it, and read only by the reads waiting when its run began.

use std::collections::BTreeMap;
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde::Deserialize;
use serde_json::Value;
use serde_json::error::Category;
use sidekicks_ipc::redaction::scrub_credentials;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::read::McpPluginVerdict;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;
use tokio::sync::Mutex;

use crate::mcp::config::InstalledPluginRoot;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::environment::{ClaudeProcessHome, compose_claude_scratch_folder};
use crate::spawn::launch::installed_build::resolve_claude_build;
use crate::spawn::one_shot_command::{ClaudeOneShotError, ClaudeOneShotExit, run_claude_one_shot};

// The longest one run of the list may take, its build's resolution included, before it is ended:
// it takes about a quarter second.
const CLAUDE_PLUGIN_LIST_TIMEOUT: Duration = Duration::from_secs(10);

// The arguments after the Claude Code command that list its plugins as JSON.
const CLAUDE_PLUGIN_LIST_ARGUMENTS: [&str; 3] = ["plugin", "list", "--json"];

// The most bytes of the list's reply read: a few megabytes, far past any person's plugins, whose
// rows run under a kilobyte each. A reply past it is never parsed.
const CLAUDE_PLUGIN_LIST_MAX_BYTES: usize = 4 * 1024 * 1024;

// What joins the reasons Claude Code gives for one plugin, in its order.
const REASON_SEPARATOR: &str = " · ";

// Each plugin id the list names, with Claude Code's verdict on it, none where it loaded it.
type ClaudeListedPlugins = BTreeMap<String, Option<McpPluginVerdict>>;

// The answer of one run of the list: what it listed, or nothing where it could not be read, and
// the number of the last read that had asked when the run began, the reads it answers.
struct ClaudePluginListAnswer {
    listed: Option<ClaudeListedPlugins>,
    answered_reads: u64,
}

// One row of the list: the plugin's id, kept only where it is a string, and its `errors` as
// written. Every other member, the plugin's server entries among them, is skipped unread.
#[derive(Deserialize)]
struct ClaudePluginListRow {
    #[serde(default, deserialize_with = "read_lenient")]
    id: Option<String>,
    #[serde(default)]
    errors: Value,
}

lenient_object!(ClaudePluginListRow);

// Why the list gave no verdict this time. No variant carries any of the list's reply.
#[derive(Debug, thiserror::Error)]
enum ClaudePluginListError {
    #[error("the Claude Code build the plugin list runs on could not be resolved")]
    Build(#[source] DriverError),
    #[error("the plugin home's scratch folder could not be made")]
    ScratchFolder(#[source] io::Error),
    #[error("Claude Code's plugin list did not run")]
    Run(#[source] ClaudeOneShotError),
    #[error("Claude Code's plugin list ran past its time bound and was ended")]
    PastTimeBound,
    #[error("Claude Code's plugin list exited with code {exit_code}")]
    Failed { exit_code: i64 },
    #[error("Claude Code's plugin list was ended by {signal}")]
    Signaled { signal: String },
    #[error("Claude Code's plugin list answered past its size bound")]
    PastSizeBound,
    #[error("Claude Code's plugin list answered with text that is not JSON ({category:?})")]
    Unparsed { category: Category },
    #[error("Claude Code's plugin list answered with JSON that is not a list")]
    NotTheList,
}

/// Claude Code's plugin list for the reads that ask for its verdicts, held by the driver: one run
/// at a time, each read answered only by a run that began after it asked, and one run answering
/// every read that was waiting when it began.
pub(crate) struct ClaudePluginList {
    sources: Arc<ClaudeSpawnSources>,
    // How many reads have asked; each read's number is the count once it asked.
    asked_reads: AtomicU64,
    // The newest run's answer, held under the lock every run is made under until the next run
    // replaces it, and read only by the reads waiting when its run began.
    newest_answer: Mutex<Option<ClaudePluginListAnswer>>,
}

impl ClaudePluginList {
    /// The list, its runs started on the services `sources` hold.
    pub(crate) fn new(sources: Arc<ClaudeSpawnSources>) -> Self {
        Self {
            sources,
            asked_reads: AtomicU64::new(0),
            newest_answer: Mutex::new(None),
        }
    }

    /// Claude Code's verdict on each of `installed_plugins` it did not settle as loaded, keyed by
    /// plugin id, from a run of the list on `plugin_home` that began after this read asked: a run
    /// under way is waited for, and the next one, shared by every read waiting by then, answers.
    /// `NotLoaded` carries its string reasons in its own words and order, several joined by ` · `,
    /// where its row names any; `Unread` where its row's `errors` holds no string reason, the list
    /// names no such id, or the list could not be read; none where its row carries no `errors` or
    /// an empty one. A row whose id is no string, or no installed plugin's, one of Claude Code's
    /// own built-in plugins among them, is passed over. A run that cannot start, passes its time
    /// bound, exits with a failure or a signal, or answers past its size bound or with no list is
    /// logged once at `warn` with Claude Code's error output, its credentials scrubbed; it fails
    /// nothing. A read dropped while it runs the list drops the run, which ends the process, and
    /// the next waiting read runs it again.
    pub(crate) async fn read_verdicts(
        &self,
        plugin_home: &Path,
        installed_plugins: &[InstalledPluginRoot],
    ) -> BTreeMap<String, McpPluginVerdict> {
        let read_number = self.asked_reads.fetch_add(1, Ordering::SeqCst) + 1;
        let mut newest_answer = self.newest_answer.lock().await;
        let is_answered = newest_answer
            .as_ref()
            .is_some_and(|answer| answer.answered_reads >= read_number);
        if !is_answered {
            let answered_reads = self.asked_reads.load(Ordering::SeqCst);
            let listed = list_claude_plugins(&self.sources, plugin_home).await;
            *newest_answer = Some(ClaudePluginListAnswer {
                listed,
                answered_reads,
            });
        }
        let listed = newest_answer
            .as_ref()
            .and_then(|answer| answer.listed.as_ref());
        installed_plugins
            .iter()
            .filter_map(|plugin| {
                let verdict = match listed.and_then(|listed| listed.get(&plugin.id)) {
                    Some(verdict) => verdict.clone(),
                    None => Some(McpPluginVerdict::Unread),
                };
                verdict.map(|verdict| (plugin.id.clone(), verdict))
            })
            .collect()
    }
}

// One run of the list on `plugin_home`, ended past its time bound: each id it lists with its
// verdict, or none where it could not be read, which is logged.
async fn list_claude_plugins(
    sources: &ClaudeSpawnSources,
    plugin_home: &Path,
) -> Option<ClaudeListedPlugins> {
    let ran = tokio::time::timeout(
        CLAUDE_PLUGIN_LIST_TIMEOUT,
        run_claude_plugin_list(sources, plugin_home),
    )
    .await;
    let listed = match ran {
        Ok(Ok((ended, reply))) => {
            read_plugin_list(&ended, reply).map_err(|error| (error, ended.error_output))
        }
        Ok(Err(error)) => Err((error, None)),
        Err(_elapsed) => Err((ClaudePluginListError::PastTimeBound, None)),
    };
    match listed {
        Ok(listed) => Some(listed),
        Err((error, error_output)) => {
            let error_output = error_output.map(|text| scrub_credentials(&text));
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                error_output = error_output.as_deref(),
                "Claude Code's plugin list could not be read, so each installed plugin's tool \
                 servers read unknown"
            );
            None
        }
    }
}

// Runs the list on `plugin_home`, its build resolved in that home's environment and its scratch
// folder made first, and answers how it ended with its reply's bytes as written, none where they
// ran past the size bound.
async fn run_claude_plugin_list(
    sources: &ClaudeSpawnSources,
    plugin_home: &Path,
) -> Result<(ClaudeOneShotExit, Option<Vec<u8>>), ClaudePluginListError> {
    let environment = sources
        .process_environment(
            ClaudeProcessHome::PluginHome {
                folder: plugin_home,
            },
            &[],
            &[],
        )
        .map_err(ClaudePluginListError::Build)?;
    let executable =
        resolve_claude_build(&sources.command_search, &sources.home_folder, environment)
            .await
            .map_err(ClaudePluginListError::Build)?;
    let scratch_folder =
        compose_claude_scratch_folder(&sources.provider_scratch_folder, plugin_home);
    tokio::fs::create_dir_all(&scratch_folder)
        .await
        .map_err(ClaudePluginListError::ScratchFolder)?;
    let mut reply: Option<Vec<u8>> = Some(Vec::new());
    let mut take_reply = |chunk: &[u8]| {
        let is_past_bound = reply
            .as_ref()
            .is_some_and(|bytes| bytes.len() + chunk.len() > CLAUDE_PLUGIN_LIST_MAX_BYTES);
        if is_past_bound {
            reply = None;
        }
        if let Some(bytes) = &mut reply {
            bytes.extend_from_slice(chunk);
        }
    };
    let ended = run_claude_one_shot(
        &sources.spawner,
        &executable,
        &CLAUDE_PLUGIN_LIST_ARGUMENTS,
        None,
        plugin_home,
        Some(&mut take_reply),
        true,
    )
    .await
    .map_err(ClaudePluginListError::Run)?;
    Ok((ended, reply))
}

// Each id a clean exit's whole reply lists, with Claude Code's verdict on it from the first row
// that names it.
fn read_plugin_list(
    ended: &ClaudeOneShotExit,
    reply: Option<Vec<u8>>,
) -> Result<ClaudeListedPlugins, ClaudePluginListError> {
    if let Some(signal) = &ended.exit.signal_name {
        return Err(ClaudePluginListError::Signaled {
            signal: signal.clone(),
        });
    }
    if !ended.is_success() {
        return Err(ClaudePluginListError::Failed {
            exit_code: ended.exit.exit_code,
        });
    }
    let reply = reply.ok_or(ClaudePluginListError::PastSizeBound)?;
    let reply = decode_inbound_json(&reply);
    let mut deserializer = serde_json::Deserializer::from_str(&reply);
    let rows = <LenientList<ClaudePluginListRow> as Lenient>::read(&mut deserializer)
        .and_then(|rows| deserializer.end().map(|()| rows))
        .map_err(|error| ClaudePluginListError::Unparsed {
            category: error.classify(),
        })?
        .ok_or(ClaudePluginListError::NotTheList)?;
    let mut listed = ClaudeListedPlugins::new();
    for row in rows.0 {
        if let Some(id) = row.id {
            listed
                .entry(id)
                .or_insert_with(|| read_plugin_verdict(&row.errors));
        }
    }
    Ok(listed)
}

// Claude Code's verdict from one row's `errors`: none where it is absent or an empty list,
// `NotLoaded` with the list's string reasons joined in order where it holds any, and `Unread`
// where it holds reasons none of which is a string or is no list.
fn read_plugin_verdict(errors: &Value) -> Option<McpPluginVerdict> {
    let errors = match errors {
        Value::Null => return None,
        Value::Array(errors) => errors,
        Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Object(_) => {
            return Some(McpPluginVerdict::Unread);
        }
    };
    if errors.is_empty() {
        return None;
    }
    let reasons: Vec<&str> = errors.iter().filter_map(Value::as_str).collect();
    Some(if reasons.is_empty() {
        McpPluginVerdict::Unread
    } else {
        McpPluginVerdict::NotLoaded {
            reason: reasons.join(REASON_SEPARATOR),
        }
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;
    use std::sync::Arc;

    use serde_json::{Value, json};
    use sidekicks_contracts::mcp::server::McpServerBindingRef;
    use sidekicks_provider::driver::mcp_server::read::{
        McpPluginVerdict, McpProbeScope, McpServersReadRequest,
    };
    use sidekicks_std::file::atomic_write::write_file_atomically;
    use sidekicks_store::data_folder::plugin_home;

    use crate::DESCRIPTOR;
    use crate::lifecycle::ClaudeDriver;
    use crate::mcp::read_claude_mcp_servers;
    use crate::session::scripted::claude_test_driver_services;

    // The stand-in list's two reasons for not loading the plugin whose manifest name Claude Code
    // refuses.
    const BROKEN_REASONS: [&str; 2] = [
        "Manifest validation error: name cannot contain spaces (in /source/broken/.claude-plugin/\
         plugin.json)",
        "Plugin broken has no valid manifest",
    ];

    // A header value only the list's row of the loaded plugin carries.
    const MARKER: &str = "MARKER-header-secret-value";

    async fn write_json(file: &Path, value: &Value) {
        tokio::fs::create_dir_all(file.parent().expect("a file sits in a folder"))
            .await
            .expect("the file's folder is made");
        tokio::fs::write(file, value.to_string())
            .await
            .expect("the file is written");
    }

    // A plugin installed at `root`, its manifest naming it `name` and its `.mcp.json` declaring
    // the one server `server`.
    async fn write_plugin(root: &Path, name: &str, server: &str) {
        write_json(
            &root.join(".claude-plugin").join("plugin.json"),
            &json!({"name": name}),
        )
        .await;
        write_json(
            &root.join(".mcp.json"),
            &json!({"mcpServers": {server: {"command": "echo", "args": ["hi"]}}}),
        )
        .await;
    }

    // `binding`'s plugin and server names.
    fn plugin_server_name(binding: &McpServerBindingRef) -> (String, String) {
        let McpServerBindingRef::Plugin {
            scope_ref,
            server_name,
            ..
        } = binding
        else {
            panic!("only plugins declare servers here: {binding:?}");
        };
        (
            scope_ref.as_str().to_owned(),
            server_name.as_str().to_owned(),
        )
    }

    // A page's read lists every installed plugin's servers: the plugin Claude Code refused, under
    // the manifest name it refused, with its reasons joined and kept out of the probe; the plugin
    // its list leaves out read unknown and kept out of the probe; and the plugin it loaded with no
    // verdict, probed. An erroring row of a plugin the home does not list, under the loaded
    // plugin's name, reaches nothing, and no value of the reply reaches the reading. The stand-in
    // answers only on the plugin home with the list's arguments. Killed by our manifest rule copy
    // kept, which leaves the refused plugin out; by the verdict dropped; by a verdict joined by
    // plugin name rather than id; by a plugin the list leaves out read as loaded; by a run on
    // another home or with other arguments; by a verdict-carrying server probed; and by the
    // reply's server entries kept.
    #[tokio::test]
    async fn a_plugin_claude_code_did_not_load_reads_its_reasons_on_each_server_unprobed() {
        let root = tempfile::tempdir().expect("a scratch folder is made");
        let home = root.path().join("home");
        let plugins = plugin_home(&home, &DESCRIPTOR.provider_id());
        let installs = root.path().join("installs");
        write_plugin(&installs.join("broken"), "bad name", "lint").await;
        write_plugin(&installs.join("good"), "good", "echo").await;
        write_plugin(&installs.join("absent"), "absent", "docs").await;
        write_json(
            &plugins.join("plugins").join("installed_plugins.json"),
            &json!({"version": 2, "plugins": {
                "broken@localtest": [{"scope": "user", "installPath": installs.join("broken")}],
                "good@localtest": [{"scope": "user", "installPath": installs.join("good")}],
                "absent@localtest": [{"scope": "user", "installPath": installs.join("absent")}],
            }}),
        )
        .await;
        let reply = root.path().join("reply.json");
        write_json(
            &reply,
            &json!([
                {
                    "id": "broken@localtest",
                    "enabled": true,
                    "installPath": installs.join("broken"),
                    "errors": BROKEN_REASONS,
                },
                {
                    "id": "good@localtest",
                    "enabled": true,
                    "installPath": installs.join("good"),
                    "mcpServers": {"echo": {
                        "type": "http",
                        "url": "https://mcp.example.test/mcp",
                        "headers": {"Authorization": format!("Bearer {MARKER}")},
                    }},
                    "mcpServerNamespace": "good",
                },
                {"id": "good@builtin", "enabled": true, "errors": ["a built-in refusal"]},
            ]),
        )
        .await;
        let programs = root.path().join("programs");
        tokio::fs::create_dir_all(&programs)
            .await
            .expect("the programs folder is made");
        write_file_atomically(
            &programs.join("claude"),
            format!(
                "#!/bin/sh\n\
                 [ \"$CLAUDE_CONFIG_DIR\" = '{}' ] || exit 1\n\
                 case \"$*\" in *' plugin list --json') ;; *) exit 1 ;; esac\n\
                 cat '{}'\n",
                plugins.display(),
                reply.display()
            ),
            0o755,
        )
        .await
        .expect("the stand-in is written");
        let mut services = claude_test_driver_services();
        services.data_folder = root.path().join("data");
        services.provider_scratch_folder = root.path().join("scratch");
        services.home_folder = home;
        services.base_environment = Arc::from([(
            "PATH".to_owned(),
            format!("{}:/usr/bin:/bin", programs.display()),
        )]);
        let driver = ClaudeDriver::new(&services);

        let reading = read_claude_mcp_servers(
            &driver,
            None,
            McpServersReadRequest {
                attached_roots: Vec::new(),
                provider_account_ids: Vec::new(),
                is_refresh: false,
                asks_plugin_verdicts: true,
                probe: McpProbeScope::EveryBinding,
                emulated_local_bindings: Vec::new(),
            },
        )
        .await
        .expect("the read answers");

        let verdicts: BTreeMap<(String, String), Option<McpPluginVerdict>> = reading
            .declarations
            .iter()
            .map(|declaration| {
                (
                    plugin_server_name(&declaration.binding),
                    declaration.plugin_verdict.clone(),
                )
            })
            .collect();
        let server = |plugin: &str, server: &str| (plugin.to_owned(), server.to_owned());
        assert_eq!(
            verdicts,
            BTreeMap::from([
                (
                    server("bad name", "lint"),
                    Some(McpPluginVerdict::NotLoaded {
                        reason: BROKEN_REASONS.join(" · "),
                    }),
                ),
                (server("good", "echo"), None),
                (server("absent", "docs"), Some(McpPluginVerdict::Unread)),
            ])
        );
        let probed: BTreeSet<(String, String)> = reading
            .probe_readings
            .iter()
            .map(|probe_reading| plugin_server_name(&probe_reading.binding))
            .collect();
        assert_eq!(probed, BTreeSet::from([server("good", "echo")]));
        assert!(
            !format!("{reading:?}").contains(MARKER),
            "a value of the list's reply reached the reading"
        );
    }
}
