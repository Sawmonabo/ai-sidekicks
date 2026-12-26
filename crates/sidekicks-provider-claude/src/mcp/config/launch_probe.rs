//! A name-wide launch exclusion needs the source Claude Code would select in this folder.
//! Its project switch keeps a declaration stopped but still reports that source.

use std::collections::{BTreeSet, HashMap};
use std::io;
use std::path::Path;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::read_folder::{ReadFolder, ReadFolderSelection};
use sidekicks_provider::driver::ProviderAccountFolders;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use sidekicks_provider::wsl::RegisteredFolder;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::run_on_blocking_thread;
use uuid::Uuid;

use super::person::LEGACY_PERSON_CONFIG_FILE;
use super::project_key::resolve_on_disk;
use super::publication::{ConfigAccess, ProjectSwitches};
use super::session_tool_servers::LaunchDeclarations;
use super::trust::TRUST_MEMBER;
use super::{
    ClaudeMcpServersFile, ClaudePersonConfigFiles, ConfigFile, DISABLED_MCP_SERVERS_MEMBER,
    MCP_SERVERS_MEMBER, PROJECTS_MEMBER, SERVERS_FILE, read_checked_file, read_json_file,
};
use crate::account::ClaudeProbeFolders;
use crate::account::credentials::CONFIG_FOLDER_VARIABLE;
use crate::mcp::loads::{CONNECTORS_SWITCH_VARIABLE, read_probe_load};
use crate::mcp::precedence::claude_reported_server_name;
use crate::session::process::account::ClaudeProcessAccount;
use crate::session::process::{
    CLAUDE_OUTPUT_LINE_MAX_BYTES, ClaudeLaunchToken, ClaudeProcessLaunch,
};
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::spawn::arguments::NO_SETTING_SOURCES;
use crate::spawn::launch::ClaudeProcessLauncher;
use crate::spawn::launch::control_only::{
    ClaudeShortProcess, compose_claude_control_only_arguments,
};
use crate::spawn::own_setup::follow_links;
use crate::spawn::settings::account_pins::telemetry_names;
use crate::spawn::settings::private_file::{
    CLAUDE_PRIVATE_FILES_FOLDER, compose_claude_private_files_folder,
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
    /// The same registration as the session, independent of the probe's private config.
    pub(crate) payer: &'a ProviderAccountFolders,
    /// The launch settings before adding exclusions for individual names.
    pub(crate) settings: &'a ClaudeSpawnSettings,
    /// Whether this process loads the person's settings files.
    pub(crate) loads_settings_files: bool,
    /// The session folder as the child spells it.
    pub(crate) working_directory: &'a Path,
}

/// A guest receives only a registered folder ID, disabled names and the expected
/// declarations' digest. Credentials and settings for the copy stay on its own disk.
#[derive(Serialize, Deserialize)]
pub(super) struct ProbeInput {
    folder: ProbeFolder,
    expected: [u8; 32],
    names: BTreeSet<String>,
    loads_settings_files: bool,
}

#[derive(Serialize, Deserialize)]
enum ProbeFolder {
    #[serde(skip)]
    Native(ReadFolderSelection, ClaudePersonConfigFiles),
    Guest(Uuid),
}

impl ProbeInput {
    fn digest(declarations: &LaunchDeclarations, disabled: &[String]) -> io::Result<[u8; 32]> {
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(declarations, disabled))?;
        Ok(*hash.finalize().as_bytes())
    }

    /// Recheck the declarations and read the selected settings before publishing either file.
    pub(super) async fn prepare(
        self,
        data: &Path,
        person: &ClaudePersonConfigFiles,
        source: &ConfigFile,
        config: LaunchDeclarations,
        disabled: &[String],
    ) -> io::Result<Vec<String>> {
        if Self::digest(&config, disabled)? != self.expected {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let resolve = |path: &Path| follow_links(path.to_owned(), &mut BTreeSet::new());
        let files = match &self.folder {
            ProbeFolder::Guest(_) => person,
            ProbeFolder::Native(_, shared) => {
                let alias = read_within_ceiling(&shared.person_config, resolve).await?;
                if alias != source.file {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                shared
            }
        };
        let key = source.project_key().ok_or(io::ErrorKind::InvalidData)?;
        let mut names = self.names;
        names.extend(config.inherited);
        names.extend(disabled.iter().cloned());
        // Keep unrelated projects and sign-in details out of the copy.
        let mut entry = Map::new();
        if let Some(trusted) = config.trusted {
            entry.insert(TRUST_MEMBER.to_owned(), Value::Bool(trusted));
        }
        if let Some(local) = config.local {
            names.extend(local.keys().cloned());
            entry.insert(MCP_SERVERS_MEMBER.to_owned(), Value::Object(local));
        }
        if let Some(user) = &config.user {
            names.extend(user.keys().cloned());
        }
        entry.insert(DISABLED_MCP_SERVERS_MEMBER.to_owned(), json!(names));
        let mut profile = json!({ (PROJECTS_MEMBER): { (key): entry } });
        if let Some(user) = config.user {
            profile[MCP_SERVERS_MEMBER] = Value::Object(user);
        }
        // Hold the highest-priority name so no other profile can override the copy.
        let mut inputs = vec![(
            LEGACY_PERSON_CONFIG_FILE.to_owned(),
            serde_json::to_vec(&profile)?,
        )];
        let mut telemetry = Vec::new();
        if self.loads_settings_files {
            // Do not queue a second read behind our own lock on the profile.
            let selected = read_within_ceiling(&files.user_settings, resolve).await?;
            if selected == source.file {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let settings = match ConfigFile::personal(&files.user_settings, data, None).await {
                Ok(settings) if settings.file != selected => {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                Ok(settings) => {
                    read_checked_file(&settings, |bytes| {
                        Ok(
                            serde_json::from_str::<Map<String, Value>>(&decode_inbound_json(bytes))
                                .ok(),
                        )
                    })
                    .await?
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error),
            };
            telemetry = telemetry_names(settings.as_ref());
            inputs.push((
                CLAUDE_USER_SETTINGS_FILE.to_owned(),
                serde_json::to_vec(&settings.unwrap_or_default())?,
            ));
        }
        source.verify().await?;
        let parent = compose_claude_private_files_folder(data);
        run_on_blocking_thread(move || match self.folder {
            ProbeFolder::Native(folder, _) => folder.prepare_private_inputs(inputs),
            ProbeFolder::Guest(id) => {
                let path = parent.join(id.to_string());
                let run = RegisteredFolder::verify(&path)?;
                run.selection().prepare_private_inputs(inputs)?;
                if !Arc::ptr_eq(&run, &RegisteredFolder::verify(&path)?) {
                    return Err(io::ErrorKind::NotConnected.into());
                }
                Ok(())
            }
        })
        .await
        .map_err(io::Error::from)?;
        Ok(telemetry)
    }
}

/// Read only names from inherited project files on the provider's disk. A linked
/// file cannot move a native probe to WSL. Fail on an oversized combined list.
pub(super) async fn inherited_names(folder: &Path) -> io::Result<BTreeSet<String>> {
    let folder = read_within_ceiling(folder, |path| resolve_on_disk(path, path)).await?;
    let mut names = BTreeSet::new();
    let mut remaining = CLAUDE_OUTPUT_LINE_MAX_BYTES;
    for parent in folder.ancestors() {
        let file = read_within_ceiling(parent, |parent| {
            resolve_on_disk(parent, &parent.join(SERVERS_FILE))
        })
        .await?;
        if let Some(file) = read_json_file::<ClaudeMcpServersFile>(&file)
            .await
            .map_err(io::Error::other)?
            && let Some(servers) = file.mcp_servers.read()
        {
            for name in servers.keys() {
                if names.insert(name.clone()) {
                    remaining = remaining
                        .checked_sub(name.len() + 1)
                        .ok_or(io::ErrorKind::FileTooLarge)?;
                }
            }
        }
    }
    Ok(names)
}

impl ClaudeLaunchProbe<'_> {
    /// Only a user switch colliding with a local or project name requires a process.
    /// The declarations identify possible collisions. Claude Code alone resolves them.
    pub(super) async fn shared_bindings(
        &self,
        access: &ConfigAccess<'_>,
        files: &ClaudePersonConfigFiles,
        switches: &ProjectSwitches,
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

        let config = switches
            .declarations
            .as_ref()
            .ok_or(io::ErrorKind::InvalidData)?;
        if !candidates.into_iter().any(|name| {
            config.inherited.contains(name)
                || config
                    .local
                    .as_ref()
                    .is_some_and(|local| local.contains_key(name))
        }) {
            return Ok(HashMap::new());
        }

        let guest = self.executable.guest.as_deref();
        if access.guest != guest {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let current = ClaudePersonConfigFiles::for_process(
            access.sources,
            guest,
            Some(&self.executable.environment),
        )
        .await?;
        if current.person_config.as_os_str() != files.person_config.as_os_str()
            || current.user_settings.as_os_str() != files.user_settings.as_os_str()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let home = ReadFolder::create(
            &access.sources.data_folder,
            guest.map(|guest| (guest, &access.sources.spawner)),
            &CLAUDE_PRIVATE_FILES_FOLDER,
        )
        .await
        .map_err(io::Error::other)?;
        let folder = if guest.is_some() {
            let id = home
                .path()
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| Uuid::try_parse(name).ok())
                .ok_or(io::ErrorKind::InvalidData)?;
            ProbeFolder::Guest(id)
        } else {
            ProbeFolder::Native(home.selection(), current)
        };
        let input = ProbeInput {
            folder,
            expected: ProbeInput::digest(config, &switches.disabled)?,
            names: off
                .iter()
                .map(claude_reported_server_name)
                .chain(session_off.iter().cloned())
                .collect(),
            loads_settings_files: self.loads_settings_files,
        };
        let telemetry = access
            .prepare_probe(self.working_directory, switches, input)
            .await?;
        let mut settings = self.settings.clone();
        // Putting this legacy member in the home can cause a write to project settings.
        settings.keep_out_mcpjson_servers(&config.disabled_mcpjson);
        self.read_profile(home, telemetry, root, settings).await
    }

    async fn read_profile(
        &self,
        home: ReadFolder,
        telemetry: Vec<String>,
        root: PlacedPath,
        mut settings: ClaudeSpawnSettings,
    ) -> io::Result<HashMap<McpServerName, McpServerBindingRef>> {
        let guest = self.executable.guest.as_deref();
        let mut arguments = compose_claude_control_only_arguments(None);
        if !self.loads_settings_files {
            arguments.extend(NO_SETTING_SOURCES.map(str::to_owned));
        }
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
            home.path()
                .to_str()
                .ok_or(io::ErrorKind::InvalidData)?
                .to_owned(),
        ));
        environment.push((CONNECTORS_SWITCH_VARIABLE.to_owned(), "false".to_owned()));
        settings.disable_all_hooks = true;
        settings.hooks = None;
        settings.pin_to_account(&environment, telemetry, rules);
        self.payer.verify().await.map_err(io::Error::from)?;
        home.verify().await.map_err(io::Error::other)?;
        let folders = ClaudeProbeFolders::with_temporary(self.payer.clone(), home.selection());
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
            token: Some(ClaudeLaunchToken::for_probe(folders, None)),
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
        // Claude can rewrite its profile after dispatch. Cleanup checks the original
        // folder and confirmed reap without requiring the launch bytes to survive.
        home.try_remove().await.map_err(io::Error::other)?;
        self.payer.verify().await.map_err(io::Error::from)?;
        report
    }
}
