//! A name-wide launch exclusion needs the source Claude Code would select in this folder.
//! Its project switch keeps a declaration stopped but still reports that source.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write as _};
use std::path::Path;

use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{PathRules, create_new_file, create_private_folder};
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_std::file::real_location::resolve_real_location;

use super::session_tool_servers::read_names;
use super::trust::TRUST_MEMBER;
use super::{
    ClaudeMcpServersFile, ClaudePersonConfigFiles, DISABLED_MCP_SERVERS_MEMBER,
    DISABLED_MCPJSON_SERVERS_KEY, MCP_SERVERS_MEMBER, PROJECTS_MEMBER, SERVERS_FILE,
    read_json_file, read_json_value, value_at,
};
use crate::account::credentials::CONFIG_FOLDER_VARIABLE;
use crate::mcp::loads::{CONNECTORS_SWITCH_VARIABLE, read_probe_load};
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::process::ClaudeProcessLaunch;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::session::settings_file::read_claude_settings_file;
use crate::spawn::arguments::NO_SETTING_SOURCES;
use crate::spawn::launch::ClaudeProcessLauncher;
use crate::spawn::launch::control_only::{
    ClaudeShortProcess, compose_claude_control_only_arguments,
};
use crate::spawn::settings::private_file::{
    PRIVATE_FILE_MODE, compose_claude_private_files_folder,
};
use crate::spawn::settings::{ClaudeLaunchSettings, ClaudeSpawnSettings};

/// A control process using this session's build, account, folder and launch restrictions.
pub(crate) struct ClaudeLaunchProbe<'a> {
    /// The launcher that owns the session and any short process it needs.
    pub(crate) launcher: &'a ClaudeProcessLauncher,
    /// The build and environment resolved for this launch.
    pub(crate) executable: &'a ResolvedProviderExecutable,
    /// The account the session starts on.
    pub(crate) account: Option<ProviderAccountId>,
    /// The launch settings before adding exclusions for individual names.
    pub(crate) settings: &'a ClaudeSpawnSettings,
    /// Whether this process loads the person's settings files.
    pub(crate) loads_settings_files: bool,
    /// The session folder as the child spells it.
    pub(crate) working_directory: &'a Path,
    /// Where the daemon keeps private process files on the host.
    pub(crate) data_folder: &'a Path,
}

impl ClaudeLaunchProbe<'_> {
    /// Only a user switch colliding with a local or project name requires a process.
    /// The declarations identify possible collisions. Claude Code alone resolves them.
    pub(super) async fn shared_bindings(
        &self,
        files: &ClaudePersonConfigFiles,
        folder: &Path,
        project_key: &str,
        root: Option<PlacedPath>,
        off: &[McpServerBindingRef],
        session_off: &[String],
    ) -> io::Result<HashMap<McpServerName, McpServerBindingRef>> {
        let Some(root) = root else {
            return Ok(HashMap::new());
        };
        // Keep just the names across the file reads so the launch future stays Send.
        let candidates: Vec<_> = off
            .iter()
            .filter_map(|binding| {
                let McpServerBindingRef::User { server_name, .. } = binding else {
                    return None;
                };
                let name = server_name.as_str();
                (!session_off.iter().any(|held| held == name)).then_some(name)
            })
            .collect();
        if candidates.is_empty() {
            return Ok(HashMap::new());
        }

        let config = read_json_value(&files.person_config).await?;
        let project = config
            .as_ref()
            .and_then(|value| value_at(value, &[PROJECTS_MEMBER, project_key]));
        let mut names = BTreeSet::new();
        let local = project.and_then(|entry| entry.get(MCP_SERVERS_MEMBER));
        if let Some(servers) = local.and_then(Value::as_object) {
            names.extend(servers.keys().cloned());
        }
        // A worktree can inherit project files above the attached root.
        for parent in resolve_real_location(folder).await?.ancestors() {
            if let Some(file) = read_json_file::<ClaudeMcpServersFile>(&parent.join(SERVERS_FILE))
                .await
                .map_err(io::Error::other)?
                && let Some(servers) = file.mcp_servers.read()
            {
                names.extend(servers.keys().cloned());
            }
        }
        if !candidates.into_iter().any(|name| names.contains(name)) {
            return Ok(HashMap::new());
        }

        // Stop all declarations, including switches whose names are absent from these files.
        names.extend(off.iter().map(claude_reported_server_name));
        names.extend(session_off.iter().cloned());
        names.extend(read_names(
            config.as_ref(),
            project_key,
            DISABLED_MCP_SERVERS_MEMBER,
        )?);
        let user = config
            .as_ref()
            .and_then(|value| value.get(MCP_SERVERS_MEMBER));
        if let Some(servers) = user.and_then(Value::as_object) {
            names.extend(servers.keys().cloned());
        }

        // Keep unrelated projects and sign-in details out of the copy.
        let mut entry = Map::new();
        for key in [TRUST_MEMBER, MCP_SERVERS_MEMBER] {
            if let Some(value) = project.and_then(|project| project.get(key)) {
                entry.insert(key.to_owned(), value.clone());
            }
        }
        entry.insert(DISABLED_MCP_SERVERS_MEMBER.to_owned(), json!(names));
        let mut profile = json!({ (PROJECTS_MEMBER): { (project_key): entry } });
        if let Some(user) = user {
            profile[MCP_SERVERS_MEMBER] = user.clone();
        }
        let mut settings = self.settings.clone();
        // Putting this legacy member in the home can cause a write to project settings.
        settings.keep_out_mcpjson_servers(&read_names(
            config.as_ref(),
            project_key,
            DISABLED_MCPJSON_SERVERS_KEY,
        )?);
        self.read_profile(files, profile, root, settings).await
    }

    async fn read_profile(
        &self,
        files: &ClaudePersonConfigFiles,
        profile: Value,
        root: PlacedPath,
        mut settings: ClaudeSpawnSettings,
    ) -> io::Result<HashMap<McpServerName, McpServerBindingRef>> {
        let guest = self.executable.guest.as_deref();
        let data = guest.map_or_else(
            || self.data_folder.to_owned(),
            |guest| guest.host_path(&guest.data),
        );
        let file_name = files
            .person_config
            .file_name()
            .expect("the config has a file name")
            .to_owned();
        let mut arguments = compose_claude_control_only_arguments(None);
        let user_settings = if self.loads_settings_files {
            read_claude_settings_file(&files.user_settings).await?
        } else {
            arguments.extend(NO_SETTING_SOURCES.map(str::to_owned));
            None
        };
        let home = tokio::task::spawn_blocking(move || -> io::Result<_> {
            let folder = compose_claude_private_files_folder(&data);
            create_private_folder(&folder)?;
            let home = tempfile::tempdir_in(folder)?;
            create_new_file(&home.path().join(file_name), PRIVATE_FILE_MODE)?
                .write_all(&serde_json::to_vec(&profile)?)?;
            if let Some(user_settings) = user_settings {
                create_new_file(
                    &home.path().join(CLAUDE_USER_SETTINGS_FILE),
                    PRIVATE_FILE_MODE,
                )?
                .write_all(&serde_json::to_vec(&user_settings)?)?;
            }
            Ok(home)
        })
        .await
        .map_err(io::Error::other)??;
        let mut environment = self.executable.environment.clone();
        let rules = if guest.is_some() {
            PathRules::Posix
        } else {
            PathRules::NATIVE
        };
        environment.retain(|(name, _)| {
            !matches!(
                rules.environment_name_key(name).as_ref(),
                CONFIG_FOLDER_VARIABLE | CONNECTORS_SWITCH_VARIABLE
            )
        });
        environment.push((
            CONFIG_FOLDER_VARIABLE.to_owned(),
            sidekicks_platforms::wsl::process_path(home.path()),
        ));
        environment.push((CONNECTORS_SWITCH_VARIABLE.to_owned(), "false".to_owned()));
        settings.disable_all_hooks = true;
        settings.hooks = None;
        settings
            .pin_to_account_home(&environment, home.path())
            .await
            .map_err(io::Error::other)?;
        let launch = ClaudeProcessLaunch {
            guest: self.executable.guest.clone(),
            start: self.executable.start.clone(),
            arguments,
            settings: ClaudeLaunchSettings::Daemon(Box::new(settings)),
            project_tool_servers: None,
            environment,
            working_folder: self.working_directory.to_owned(),
            provider_session_id: mint_uuid_v7().to_string(),
            account: ClaudeProcessAccount::new(self.account.clone()),
            token: None,
            telemetry_target: None,
        };
        let probe = ClaudeShortProcess::launch(self.launcher, launch)
            .await
            .map_err(io::Error::other)?;
        let report = async {
            probe.initialize().await.map_err(io::Error::other)?;
            let (load, _) = read_probe_load(&*probe.process, Some(root), self.account.clone())
                .await
                .map_err(io::Error::other)?;
            Ok(load.bindings)
        }
        .await;
        probe.close().await;
        tokio::task::spawn_blocking(move || home.close())
            .await
            .map_err(io::Error::other)??;
        report
    }
}
