//! Claude Code adds a server from stdin and removes it through its scoped command.
//! Updates edit only changed members under the original selection. The read-back
//! checks Claude Code's answer and the exact configuration selected for this write.

use std::error::Error;
use std::path::{Path, PathBuf};

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::policy::McpKeepOutPolicy;
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName, McpWritableBindingRef};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::write::{
    McpServerObserved, McpServerObservedEntry, McpServerWrite, McpServerWriteOutcome,
    McpServerWriteRefusal, McpWriteFailureWords,
};
use sidekicks_provider::spawn_environment::remove_environment_names;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::output_tail::NO_OUTPUT;
use tokio::time::Instant;
use zeroize::Zeroizing;

use super::edit::refused_by_daemon;
use super::observe::observe_claude_mcp_server;
use super::publication::{CommandTarget, ConfigAccess};
use super::{ClaudePersonConfigFiles, is_refused};
use crate::lifecycle::ClaudeDriver;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;
use crate::spawn::one_shot_command::{
    CLAUDE_MCP_WRITE_TIMEOUT, ClaudeCommandInput, ClaudeMcpAction, ClaudeOneShotError,
    run_claude_one_shot,
};

/// Claude Code's command group for its MCP servers.
const MCP_COMMAND: &str = "mcp";

/// The dash argument asks Claude Code to read the declaration from stdin.
const ADD_COMMAND: &str = "add-json";

/// The command that removes a server.
const REMOVE_COMMAND: &str = "remove";

/// The command that reads a server back.
const GET_COMMAND: &str = "get";

/// The flag naming the scope a command writes.
const SCOPE_FLAG: &str = "--scope";

/// What the daemon's words for a write that no command could make begin with.
const UNWRITTEN_CONTEXT: &str = "Claude Code's MCP config was not written";

/// Where a write of one binding runs its commands.
struct ClaudeMcpWritePlace<'binding> {
    /// The server's name.
    server_name: &'binding McpServerName,
    /// The scope Claude Code's commands name.
    scope: &'static str,
    /// The project's root for a `project` or `local` binding, the person's home folder for a
    /// `user` one.
    working_folder: PathBuf,
}

/// One `claude mcp` command of a write: the build it runs, the folder it runs in and the deadline
/// the whole write runs under.
struct ClaudeMcpCommand<'write> {
    /// The daemon's services the command starts from.
    sources: &'write ClaudeSpawnSources,
    /// The person's Claude Code build, in the person's environment.
    executable: &'write ResolvedProviderExecutable,
    /// The name, scope and folder checked before dispatch.
    place: &'write ClaudeMcpWritePlace<'write>,
    /// When the write gives up on the command.
    deadline: Instant,
}

impl ClaudeDriver {
    /// The person's own Claude Code config files and the person's config folder for Claude Code,
    /// where every binding's entry is read.
    pub(crate) async fn mcp_config_in(
        &self,
        guest: Option<&sidekicks_provider::wsl::GuestHome>,
    ) -> Result<(ClaudePersonConfigFiles, PathBuf), DriverError> {
        let person = ClaudePersonConfigFiles::for_process(&self.sources, guest, None)
            .await
            .map_err(config_unreadable)?;
        let plugins = person
            .user_settings
            .parent()
            .expect("settings are in a config folder")
            .to_owned();
        Ok((person, plugins))
    }

    /// What Claude Code's config holds for `binding`, read from the person's own files and the
    /// plugins in the person's config folder. Refuses `mcp.server.configUnreadable` where the system
    /// refused access to the file that holds its entry; fails as the config read fails otherwise.
    pub(crate) async fn observe_mcp_server(
        &self,
        binding: &McpServerBindingRef,
    ) -> Result<McpServerObserved, DriverError> {
        let guest =
            match sidekicks_provider::driver::mcp_server::read::binding_distribution(binding) {
                Some(place) => Some(
                    sidekicks_provider::wsl::prepare_home(
                        &self.sources.spawner,
                        place,
                        &crate::DESCRIPTOR,
                        None,
                    )
                    .await
                    .map_err(|error| DriverError::Internal(Box::new(error)))?,
                ),
                None => None,
            };
        let (person, plugin_home) = self.mcp_config_in(guest.as_ref()).await?;
        if matches!(
            binding,
            McpServerBindingRef::Project { .. }
                | McpServerBindingRef::Local { .. }
                | McpServerBindingRef::User { .. }
        ) {
            return ConfigAccess {
                sources: &self.sources,
                guest: guest.as_ref(),
                person: &person,
            }
            .observe(binding)
            .await
            .map_err(config_unreadable);
        }
        observe_claude_mcp_server(&person, &plugin_home, binding)
            .await
            .map_err(|error| {
                if is_refused(&error) {
                    config_unreadable(error)
                } else {
                    DriverError::Internal(Box::new(error))
                }
            })
    }

    /// Writes `write` to the person's own Claude Code config against `before`, every step under
    /// one deadline [`CLAUDE_MCP_WRITE_TIMEOUT`] away. A switch is refused, since Claude Code's is
    /// the daemon's own. A failed add or removal returns a refusal only when the original entry
    /// is confirmed on the same profile. A signal, deadline, failed wait or inconclusive
    /// read-back leaves the write `Unknown`.
    pub(crate) async fn write_mcp_server(
        &self,
        write: &McpServerWrite,
        before: &McpServerObserved,
    ) -> McpServerWriteOutcome {
        let deadline = Instant::now() + CLAUDE_MCP_WRITE_TIMEOUT;
        let (binding, desired) = match write {
            McpServerWrite::Upsert { binding, entry } => (binding, Some(entry)),
            McpServerWrite::Remove { binding } => (binding, None),
            // No switch is sent here: a project's goes through Claude Code's own project switch,
            // and one for every project stays the daemon's, so this refusal carries no words.
            McpServerWrite::SetEnabled { .. } => {
                return McpServerWriteOutcome::Refused(McpServerWriteRefusal::Provider {
                    words: McpWriteFailureWords::service(""),
                });
            }
        };
        let sources = &self.sources;
        let guest = match sidekicks_provider::driver::mcp_server::read::binding_distribution(
            &binding.binding(),
        ) {
            Some(place) => match sidekicks_provider::wsl::prepare_home(
                &sources.spawner,
                place,
                &crate::DESCRIPTOR,
                None,
            )
            .await
            {
                Ok(home) => Some(std::sync::Arc::new(home)),
                Err(error) => return refused_by_daemon(UNWRITTEN_CONTEXT, &error),
            },
            None => None,
        };
        // A parent session marker can make add-json reject stdin. Keep the person's
        // configuration folder and apply the same exclusions on the selected disk.
        let (mut environment, rules) = guest.as_ref().map_or_else(
            || {
                (
                    sources.base_environment.snapshot().to_vec(),
                    PathRules::NATIVE,
                )
            },
            |home| (home.environment.clone(), PathRules::Posix),
        );
        remove_environment_names(
            &mut environment,
            crate::DESCRIPTOR.withheld_environment_names,
            rules,
        );
        let executable = match self
            .launcher
            .resolve_session_build(
                &sources.command_search,
                &sources.home_folder,
                guest.as_ref(),
                environment,
            )
            .await
        {
            Ok(executable) => executable,
            Err(error) => return refused_by_daemon(UNWRITTEN_CONTEXT, &error),
        };
        let home = guest
            .as_deref()
            .map_or(&sources.home_folder, |guest| &guest.user_home);
        let place = ClaudeMcpWritePlace::of(binding, home);
        let command = ClaudeMcpCommand {
            sources,
            executable: &executable,
            place: &place,
            deadline,
        };
        let person = match ClaudePersonConfigFiles::for_process(
            sources,
            guest.as_deref(),
            Some(&executable.environment),
        )
        .await
        {
            Ok(person) => person,
            Err(error) => return refused_by_daemon(UNWRITTEN_CONTEXT, &error),
        };
        let access = ConfigAccess {
            sources,
            guest: guest.as_deref(),
            person: &person,
        };
        let binding = binding.binding();
        let selected = match access.prepare(&binding, before, desired, deadline).await {
            Ok(selected) => selected,
            Err(outcome) => return outcome,
        };
        let unknown = McpServerWriteOutcome::Unknown {
            reload_failure: None,
        };
        let target = |expected| CommandTarget {
            access: &access,
            binding: &binding,
            selected: &selected,
            expected,
        };
        let (mutation, previous) = match (&before.entry, desired) {
            (McpServerObservedEntry::Absent, Some(entry)) => {
                let bytes = match serde_json::to_vec(entry.members()) {
                    Ok(bytes) => Zeroizing::new(bytes),
                    Err(error) => return refused_by_daemon(UNWRITTEN_CONTEXT, &error),
                };
                (
                    command
                        .run(ClaudeMcpAction::Add(&bytes), target(None))
                        .await,
                    None,
                )
            }
            (McpServerObservedEntry::Present(entry), None) => (
                command
                    .run(ClaudeMcpAction::Remove, target(Some(entry)))
                    .await,
                Some(entry),
            ),
            // Preparation already edited an existing declaration in place.
            (McpServerObservedEntry::Present(_), Some(_)) => (Ok(()), None),
            (McpServerObservedEntry::Switch(_), _) | (McpServerObservedEntry::Absent, None) => {
                return McpServerWriteOutcome::Refused(McpServerWriteRefusal::EntryChanged);
            }
        };
        if let Err(outcome) = mutation {
            // A launch error can follow dispatch. Only the unchanged selection and
            // original declaration can confirm a refusal of either scoped command.
            if matches!(outcome, McpServerWriteOutcome::Refused(_))
                && matches!(
                    tokio::time::timeout_at(
                        deadline,
                        access.confirmed(&binding, selected, previous)
                    )
                    .await,
                    Ok(true)
                )
            {
                return outcome;
            }
            return unknown;
        }
        if let Some(entry) = desired
            && command
                .run(ClaudeMcpAction::Get, target(Some(entry)))
                .await
                .is_err()
        {
            return unknown;
        }
        match tokio::time::timeout_at(deadline, access.confirmed(&binding, selected, desired)).await
        {
            Ok(true) => McpServerWriteOutcome::Applied {
                reload_failure: None,
            },
            Ok(false) | Err(_) => unknown,
        }
    }
}

fn config_unreadable(error: impl Error + Send + Sync + 'static) -> DriverError {
    DomainError::new(
        "The Claude Code config file for this server could not be read.",
        RefusalCode::McpServerConfigUnreadable,
    )
    .with_source(error)
    .into()
}

impl<'binding> ClaudeMcpWritePlace<'binding> {
    /// The place of `binding`, whose commands run in `home` where it names no project.
    fn of(binding: &'binding McpWritableBindingRef, home: &Path) -> Self {
        match binding {
            McpWritableBindingRef::User { server_name, .. } => Self {
                server_name,
                scope: "user",
                working_folder: home.to_path_buf(),
            },
            McpWritableBindingRef::Project {
                scope_ref,
                server_name,
                ..
            } => Self {
                server_name,
                scope: "project",
                working_folder: PathBuf::from(scope_ref.as_str()),
            },
            McpWritableBindingRef::Local {
                scope_ref,
                server_name,
                ..
            } => Self {
                server_name,
                scope: "local",
                working_folder: PathBuf::from(scope_ref.as_str()),
            },
        }
    }

    // The command saw the entire declaration. Never forward arbitrary stderr, even
    // a fragment with no quotes. Accept only complete replies naming this binding.
    fn add_refusal(&self, message: &str) -> Option<McpServerWriteRefusal> {
        let verdict = |prefix, suffix| {
            McpWriteFailureWords::name_verdict(message, self.server_name, prefix, suffix)
        };
        let cannot_add = "Cannot add MCP server \"";
        if let Some(words) = verdict(
            "Invalid name ",
            ". Names can only contain letters, numbers, hyphens, and underscores.",
        )
        .or_else(|| verdict(cannot_add, "\": this name is reserved."))
        {
            return Some(McpServerWriteRefusal::EntryInvalid { words });
        }
        for (suffix, policy) in [
            (
                "\": server is explicitly blocked by enterprise policy",
                McpKeepOutPolicy::DeniedMcpServers,
            ),
            (
                "\": not allowed by enterprise policy",
                McpKeepOutPolicy::AllowedMcpServers,
            ),
        ] {
            if let Some(words) = verdict(cannot_add, suffix) {
                return Some(McpServerWriteRefusal::BlockedByPolicy { policy, words });
            }
        }
        // An add was dispatched only for an absent name. A duplicate must name that scope.
        let conflict = match self.scope {
            "project" => " already exists in .mcp.json",
            "local" => " already exists in local config",
            "user" => " already exists in user config",
            _ => return None,
        };
        verdict("MCP server ", conflict).map(|_| McpServerWriteRefusal::EntryChanged)
    }
}

impl ClaudeMcpCommand<'_> {
    /// Runs `claude mcp` for `action` and answers once it exited with code 0. Ends with the
    /// outcome the write takes otherwise: refused in the daemon's words where it cannot start, in
    /// its own error output's where it exits with a failure, and `Unknown` where a signal ends it,
    /// its wait fails or the deadline passes, which kills it.
    async fn run(
        &self,
        action: ClaudeMcpAction<'_>,
        target: CommandTarget<'_>,
    ) -> Result<(), McpServerWriteOutcome> {
        let command = match action {
            ClaudeMcpAction::Add(_) => ADD_COMMAND,
            ClaudeMcpAction::Get => GET_COMMAND,
            ClaudeMcpAction::Remove => REMOVE_COMMAND,
        };
        let mut arguments = vec![MCP_COMMAND, command];
        let name = self.place.server_name.as_str();
        let scope = [SCOPE_FLAG, self.place.scope];
        // A leading dash must never let an untrusted name set command options.
        if name.starts_with('-') {
            if command != GET_COMMAND {
                arguments.extend(scope);
            }
            arguments.push("--");
        }
        arguments.push(name);
        if command == ADD_COMMAND {
            arguments.push("-");
        }
        if !name.starts_with('-') && command != GET_COMMAND {
            arguments.extend(scope);
        }
        let ran = tokio::time::timeout_at(
            self.deadline,
            run_claude_one_shot(
                &self.sources.spawner,
                self.executable,
                &arguments,
                None,
                &self.place.working_folder,
                None,
                ClaudeCommandInput::Mcp { action, target },
            ),
        )
        .await;
        let ended = match ran {
            Ok(Ok(ended)) => ended,
            Ok(Err(
                error @ (ClaudeOneShotError::Start(_) | ClaudeOneShotError::SettingsCopy(_)),
            )) => {
                return Err(refused_by_daemon(UNWRITTEN_CONTEXT, &error));
            }
            Ok(Err(error @ ClaudeOneShotError::Wait(_))) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "a Claude Code MCP command's end is not known"
                );
                return Err(McpServerWriteOutcome::Unknown {
                    reload_failure: None,
                });
            }
            Err(_elapsed) => {
                return Err(McpServerWriteOutcome::Unknown {
                    reload_failure: None,
                });
            }
        };
        if ended.exit.signal_name.is_some() {
            return Err(McpServerWriteOutcome::Unknown {
                reload_failure: None,
            });
        }
        if ended.is_success() {
            return Ok(());
        }
        let refusal = match ended.error_output.as_deref() {
            None | Some(NO_OUTPUT) => None,
            Some(message) if command == ADD_COMMAND => self.place.add_refusal(message),
            Some(message) => Some(McpServerWriteRefusal::Provider {
                words: McpWriteFailureWords::provider(message),
            }),
        };
        Err(refusal.map_or_else(
            || McpServerWriteOutcome::refused_in_words(""),
            McpServerWriteOutcome::Refused,
        ))
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rstest::rstest;
    use serde_json::{Value, json};
    use sidekicks_contracts::mcp::server::McpWritableBindingRef;
    use sidekicks_platforms::{make_folder_link, real_path};
    use sidekicks_provider::driver::mcp_server::write::{
        McpServerEntry, McpServerWrite, McpServerWriteOutcome, McpServerWriteRefusal,
    };
    use sidekicks_std::file::atomic_write::write_file_atomically;
    use tempfile::TempDir;

    use crate::lifecycle::ClaudeDriver;
    use crate::session::scripted::claude_test_driver_services;
    use crate::spawn::settings::ClaudeSpawnSettings;

    // A driver whose `claude` is a stand-in under a scratch folder: it appends its physical
    // working folder, its `CLAUDE_CONFIG_DIR` and its arguments to the folder's `commands`
    // record, and exits 1 with a quoted value on its error output once a `refuse` file is there.
    struct StandIn {
        root: TempDir,
        driver: ClaudeDriver,
    }

    impl StandIn {
        async fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            let programs = root.path().join("programs");
            for folder in ["programs", "home", "config", "project"] {
                tokio::fs::create_dir_all(root.path().join(folder))
                    .await
                    .unwrap();
            }
            make_folder_link(
                &root.path().join("project"),
                &root.path().join("project-link"),
            )
            .unwrap();
            write_file_atomically(
                &programs.join("claude"),
                format!(
                    "#!/bin/sh\nprintf '%s|%s|%s\\n' \"$(pwd -P)\" \"$CLAUDE_CONFIG_DIR\" \"$*\" \
                     >> '{commands}'\n[ -e '{refuse}' ] && {{ printf '%s\\n' \
                     'Error: invalid value \"SECRET-STRING\"' >&2; exit 1; }}\n\
                     if [ \"$4\" = add-json ]; then\n\
                     {{ printf '%s' '{{\"mcpServers\":{{\"docs\":'; cat /dev/stdin; printf '%s' '}}}}'; }} \
                     > \"$CLAUDE_CONFIG_DIR/.claude.json\"; fi\nexit 0\n",
                    commands = root.path().join("commands").display(),
                    refuse = root.path().join("refuse").display(),
                ),
                0o755,
            )
            .await
            .unwrap();
            let mut services = claude_test_driver_services();
            services.data_folder = root.path().join("data");
            services.provider_scratch_folder = root.path().join("scratch");
            services.home_folder = root.path().join("home");
            services.base_environment = sidekicks_platforms::LoginEnvironment::fixed([
                (
                    "PATH".to_owned(),
                    format!("{}:/usr/bin:/bin", programs.display()),
                ),
                (
                    "CLAUDE_CONFIG_DIR".to_owned(),
                    root.path().join("config").display().to_string(),
                ),
            ]);
            let driver = ClaudeDriver::new(&services);
            Self { root, driver }
        }

        fn folder(&self, name: &str) -> PathBuf {
            self.root.path().join(name)
        }

        // The `docs` binding at `scope`, a `project` or `local` one in the scratch project, reached
        // through a link to it.
        fn binding(&self, scope: &str) -> McpWritableBindingRef {
            let mut binding = json!({"scope": scope, "provider": "claude", "serverName": "docs"});
            if scope != "user" {
                binding["scopeRef"] = json!(self.folder("project-link").display().to_string());
            }
            serde_json::from_value(binding).unwrap()
        }

        // The key Claude Code files the scratch project under: its folder with every link
        // resolved.
        fn project_key(&self) -> String {
            real_path(&self.folder("project"))
                .unwrap()
                .display()
                .to_string()
        }

        // One line of the record: the command run in `folder` with `arguments`, after the
        // export-off settings.
        fn command_line(&self, folder: &Path, arguments: &str) -> String {
            format!(
                "{}|{}|--settings {} mcp {arguments}\n",
                real_path(folder).unwrap().display(),
                self.folder("config").display(),
                serde_json::to_string(&ClaudeSpawnSettings::export_off())
                    .expect("the settings document serializes")
            )
        }

        async fn commands(&self) -> String {
            tokio::fs::read_to_string(self.folder("commands"))
                .await
                .unwrap_or_default()
        }
    }

    // The provider receives the declaration only on stdin. Its read-back and the
    // selected file must agree before an add can be acknowledged.
    #[rstest]
    #[case::user("user")]
    #[tokio::test]
    async fn an_add_edits_its_scopes_file_and_puts_no_value_on_a_command_line(#[case] scope: &str) {
        let stand_in = StandIn::new().await;
        let project = stand_in.project_key();
        let added = json!({
            "command": "npx",
            "args": ["docs"],
            "env": {"DOCS_TOKEN": "SECRET-VALUE"},
        });
        let binding = stand_in.binding(scope);
        let before = stand_in
            .driver
            .observe_mcp_server(&binding.binding())
            .await
            .expect("the binding reads");
        let write = McpServerWrite::Upsert {
            binding,
            entry: McpServerEntry::from_json(added.clone()),
        };

        let outcome = stand_in.driver.write_mcp_server(&write, &before).await;

        assert_eq!(
            outcome,
            McpServerWriteOutcome::Applied {
                reload_failure: None
            }
        );
        let folder = stand_in.folder(if scope == "user" { "home" } else { "project" });
        let commands = stand_in.commands().await;
        assert_eq!(
            commands,
            stand_in.command_line(&folder, "add-json docs - --scope user")
                + &stand_in.command_line(&folder, "get docs")
        );
        assert!(!commands.contains("SECRET-VALUE"));
        let (file, expected) = match scope {
            "user" => (
                stand_in.folder("config").join(".claude.json"),
                json!({"mcpServers": {"docs": added}}),
            ),
            "local" => (
                stand_in.folder("config").join(".claude.json"),
                json!({"projects": {project: {"mcpServers": {"docs": added}}}}),
            ),
            _ => (
                stand_in.folder("project").join(".mcp.json"),
                json!({"mcpServers": {"docs": added}}),
            ),
        };
        let after: Value =
            serde_json::from_str(&tokio::fs::read_to_string(&file).await.unwrap()).unwrap();
        assert_eq!(after, expected);
    }

    // A command that exits with a failure refuses the write in its own words with no value it
    // quoted. Killed by its raw error output in the words.
    #[tokio::test]
    async fn a_refusal_carries_no_value_the_command_quoted() {
        let stand_in = StandIn::new().await;
        tokio::fs::write(
            stand_in.folder("config").join(".claude.json"),
            json!({"mcpServers": {"docs": {"command": "npx"}}}).to_string(),
        )
        .await
        .unwrap();
        tokio::fs::write(stand_in.folder("refuse"), "")
            .await
            .unwrap();
        let binding = stand_in.binding("user");
        let before = stand_in
            .driver
            .observe_mcp_server(&binding.binding())
            .await
            .expect("the binding reads");
        let write = McpServerWrite::Remove { binding };
        let outcome = stand_in.driver.write_mcp_server(&write, &before).await;

        let McpServerWriteOutcome::Refused(McpServerWriteRefusal::Provider { words }) = outcome
        else {
            panic!("a failed command refuses the write: {outcome:?}");
        };
        let detail = words
            .provider_failure_detail()
            .expect("the command refused");
        assert_eq!(detail.as_str(), "Error: invalid value …");
        assert!(!words.to_string().contains("SECRET-STRING"));
    }
}
