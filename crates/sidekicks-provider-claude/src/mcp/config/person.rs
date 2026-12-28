//! Where Claude Code reads the user's and account's own configuration.

use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::{HeldFolder, PathRules, check_isolated_file, distribution_of};
use sidekicks_provider::account::credential_home::{
    check_managed_home, home_path, is_managed_profile,
};
use sidekicks_provider::installation::UpdateSource;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::bounded_read::{FILE_READ_CEILING, read_within_ceiling};
use sidekicks_std::keyed_lock::{KeyHold, KeyedLock};

use super::project_key::project_key_on_disk;
use crate::DESCRIPTOR;
use crate::account::credentials::CUSTOM_SIGN_IN_HOST_VARIABLE;
use crate::session::distribution::Request;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::spawn::environment::{ClaudeConfigPlaces, claude_profile_places};
use crate::spawn::own_setup::follow_links;

// A read that settles an interrupted edit must wait for the last blocking worker.
static PUBLICATIONS: LazyLock<KeyedLock<PathBuf>> = LazyLock::new(KeyedLock::new);

// The stem of the person's own config file, `.claude<suffix>.json`, which holds the `user` and
// per-project servers.
const PERSON_CONFIG_FILE_STEM: &str = ".claude";
// The suffix the config file takes where Claude Code's sign-in moves to a custom host.
const CUSTOM_SIGN_IN_CONFIG_SUFFIX: &str = "-custom-oauth";
/// A nonempty legacy file takes precedence over both standard and custom profiles.
pub(super) const LEGACY_PERSON_CONFIG_FILE: &str = ".config.json";

/// Which config file Claude Code uses when the legacy file is empty or absent.
/// Only this choice travels to a guest, never the sign-in URL.
#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum ConfigProfile {
    /// Claude Code's default host.
    Standard,
    /// A custom sign-in host.
    Custom,
}

impl ConfigProfile {
    /// Resolve the choice in the same environment as the process.
    pub(crate) fn in_environment(environment: &[(String, String)], rules: PathRules) -> Self {
        if rules
            .environment_value(environment, CUSTOM_SIGN_IN_HOST_VARIABLE)
            .is_some_and(|host| !host.is_empty())
        {
            Self::Custom
        } else {
            Self::Standard
        }
    }

    fn file_name(self) -> String {
        let suffix = match self {
            Self::Standard => "",
            Self::Custom => CUSTOM_SIGN_IN_CONFIG_SUFFIX,
        };
        format!("{PERSON_CONFIG_FILE_STEM}{suffix}.json")
    }

    fn files(self, folder: &Path) -> io::Result<(PathBuf, Vec<PathBuf>)> {
        let standard = Self::Standard.file_name();
        let custom = Self::Custom.file_name();
        let mut present = Vec::new();
        let mut selected = folder.join(self.file_name());
        for name in [LEGACY_PERSON_CONFIG_FILE, &standard, &custom] {
            check_isolated_file(folder, Path::new(name))?;
            let path = folder.join(name);
            match path.symlink_metadata() {
                Ok(file) if file.is_file() => {
                    if file.len() > 0 {
                        if name == LEGACY_PERSON_CONFIG_FILE {
                            selected.clone_from(&path);
                        }
                        present.push(path);
                    }
                }
                Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => return Err(error),
            }
        }
        present.retain(|path| path != &selected);
        Ok((selected, present))
    }

    /// Capture the selected profile and any older profiles with live grants. Each edit
    /// checks that selection again after acquiring Claude Code's lock.
    pub(super) async fn checked_files(
        self,
        data: &Path,
        account: &ProviderAccountId,
    ) -> io::Result<(ConfigFile, Vec<ConfigFile>)> {
        let account = account.clone();
        read_within_ceiling(data, move |data| {
            let folder = home_path(data, &account);
            check_folder(data, &account, &folder)?;
            let parent = Arc::new(HeldFolder::open(&folder)?);
            let (selected, others) = self.files(&folder)?;
            parent.require_named_entry(&folder)?;
            check_folder(data, &account, &folder)?;
            let choice = ProfileChoice {
                data: data.to_owned(),
                account,
                profile: self,
                selected: selected.clone(),
            };
            let checked = |file: PathBuf| ConfigFile {
                path: file.clone(),
                file,
                parent: Arc::clone(&parent),
                choice: Some(choice.clone()),
                project: None,
                legacy: None,
                personal: None,
                _publication: None,
            };
            Ok((checked(selected), others.into_iter().map(checked).collect()))
        })
        .await
    }
}

#[derive(Clone)]
struct ProfileChoice {
    data: PathBuf,
    account: ProviderAccountId,
    profile: ConfigProfile,
    selected: PathBuf,
}

#[derive(Clone)]
struct ProjectChoice {
    working: PathBuf,
    key: String,
}

fn check_folder(data: &Path, account: &ProviderAccountId, folder: &Path) -> io::Result<()> {
    if !check_managed_home(data, account, folder, Some(&DESCRIPTOR))? {
        return Err(io::ErrorKind::NotFound.into());
    }
    Ok(())
}

/// One validated file to read and edit. The original name supplies Claude Code's lock.
/// Both the resolved file and the identity of its parent must remain stable.
#[derive(Clone)]
pub(crate) struct ConfigFile {
    /// The path as Claude Code names it.
    pub(super) path: PathBuf,
    /// The target of any personal link.
    pub(super) file: PathBuf,
    /// Keep the selected directory open through the final verification.
    pub(super) parent: Arc<HeldFolder>,
    choice: Option<ProfileChoice>,
    project: Option<ProjectChoice>,
    legacy: Option<PathBuf>,
    personal: Option<ClaudePersonConfigFiles>,
    _publication: Option<Arc<KeyHold<'static, PathBuf>>>,
}

impl ConfigFile {
    /// A deliberate edit of a personal or project file may follow a link outside private
    /// storage. A file shared with another path never supplies an edit.
    pub(crate) async fn personal(
        path: &Path,
        data: &Path,
        legacy: Option<PathBuf>,
    ) -> io::Result<Self> {
        if !path.is_absolute() || distribution_of(path).is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let checked = read_within_ceiling(path, move |path| {
            let file = follow_links(path.to_owned(), &mut BTreeSet::new())?;
            let parent = file.parent().ok_or(io::ErrorKind::InvalidInput)?;
            Ok(Self {
                path: path.to_owned(),
                parent: Arc::new(HeldFolder::open(parent)?),
                file,
                choice: None,
                project: None,
                legacy,
                personal: None,
                _publication: None,
            })
        })
        .await?;
        if !checked.file.is_absolute()
            || distribution_of(&checked.file).is_some()
            || is_managed_profile(data, &checked.file).await?
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let hold = tokio::time::timeout(
            FILE_READ_CEILING,
            PUBLICATIONS.acquire(checked.file.clone()),
        )
        .await
        .map_err(|error| io::Error::new(io::ErrorKind::TimedOut, error))?;
        let checked = Self {
            _publication: Some(Arc::new(hold)),
            ..checked
        };
        checked.verify().await?;
        Ok(checked)
    }

    /// Keep the original worktree selection through lock waits and readback.
    pub(super) fn bind_project(&mut self, working: &Path, key: String) {
        self.project = Some(ProjectChoice {
            working: working.to_owned(),
            key,
        });
    }

    /// The checked projects-map key, absent for a whole-profile or project-file edit.
    pub(super) fn project_key(&self) -> Option<&str> {
        self.project.as_ref().map(|project| project.key.as_str())
    }

    /// Check for a reassigned worktree on the blocking thread before reporting success.
    pub(super) fn verify_project_now(&self) -> io::Result<()> {
        if let Some(project) = &self.project
            && project_key_on_disk(&project.working)? != project.key
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    /// A project file may not also be a destination of the person's profile or settings.
    pub(super) async fn exclude_personal(
        &mut self,
        person: &ClaudePersonConfigFiles,
    ) -> io::Result<()> {
        self.personal = Some(person.clone());
        self.verify().await
    }

    /// Recheck the selected file and its parent before a lock attempt or file read.
    pub(super) async fn verify(&self) -> io::Result<()> {
        let check = self.clone();
        read_within_ceiling(&self.path, move |_| check.verify_now()).await
    }

    /// Check again on the thread that owns the pending write.
    pub(super) fn verify_now(&self) -> io::Result<()> {
        let folder = self.file.parent().ok_or(io::ErrorKind::InvalidInput)?;
        if let Some(choice) = &self.choice {
            check_folder(&choice.data, &choice.account, folder)?;
            if choice.profile.files(folder)?.0 != choice.selected {
                return Err(io::ErrorKind::InvalidData.into());
            }
        } else if follow_links(self.path.clone(), &mut BTreeSet::new())? != self.file {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if let Some(person) = &self.personal {
            let legacy = person
                .user_settings
                .with_file_name(LEGACY_PERSON_CONFIG_FILE);
            for selected in [&person.person_config, &person.user_settings, &legacy] {
                let path = follow_links(selected.clone(), &mut BTreeSet::new())?;
                if sidekicks_platforms::contains_location(&path, &self.file)? {
                    return Err(io::ErrorKind::PermissionDenied.into());
                }
            }
            if uses_legacy(&legacy)? != (person.person_config == legacy) {
                return Err(io::ErrorKind::InvalidData.into());
            }
        }
        if let Some(legacy) = &self.legacy
            && uses_legacy(legacy)? != (&self.path == legacy)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.parent.require_named_entry(folder)?;
        let name = self.file.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        drop(self.parent.open_isolated_file(folder, Path::new(name))?);
        self.verify_project_now()
    }
}

/// Verify the active files, including the legacy selection, on the disk that owns them.
/// A disabled host's config cannot block the selected host.
pub(crate) async fn check_person_paths(
    data: &Path,
    environment: &[(String, String)],
    home: &Path,
) -> io::Result<ClaudePersonConfigFiles> {
    select_person_paths(data, environment, home, false).await
}

async fn select_person_paths(
    data: &Path,
    environment: &[(String, String)],
    home: &Path,
    for_update: bool,
) -> io::Result<ClaudePersonConfigFiles> {
    let places = claude_profile_places(environment, PathRules::NATIVE, home);
    for folder in [&places.config_folder, &places.config_file_folder] {
        if !folder.is_absolute() || distribution_of(folder).is_some() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
    }
    let profile = ConfigProfile::in_environment(environment, PathRules::NATIVE);
    let current = places.config_file_folder.join(profile.file_name());
    let (files, paths) = read_within_ceiling(&places.config_folder, move |folder| {
        let resolve = |path: PathBuf| {
            if for_update {
                UpdateSource::require_native_path(&path)?;
            }
            follow_links(path, &mut BTreeSet::new())
        };
        let legacy = folder.join(LEGACY_PERSON_CONFIG_FILE);
        let user_settings = folder.join(CLAUDE_USER_SETTINGS_FILE);
        let mut paths = vec![resolve(user_settings.clone())?, resolve(legacy.clone())?];
        let person_config = if uses_legacy(&legacy)? {
            legacy
        } else {
            paths.push(resolve(current.clone())?);
            current
        };
        for path in &paths {
            let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
            let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
            if folder.try_exists()? {
                check_isolated_file(folder, Path::new(name))?;
            }
        }
        paths.push(resolve(folder.to_owned())?);
        Ok((
            ClaudePersonConfigFiles {
                person_config,
                user_settings,
            },
            paths,
        ))
    })
    .await?;
    for path in paths {
        if !path.is_absolute()
            || distribution_of(&path).is_some()
            || is_managed_profile(data, &path).await?
        {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    let legacy = files
        .user_settings
        .with_file_name(LEGACY_PERSON_CONFIG_FILE);
    let still_legacy = read_within_ceiling(&legacy, move |path| {
        if for_update {
            UpdateSource::require_native_path(path)?;
        }
        uses_legacy(path)
    })
    .await?;
    if still_legacy != (files.person_config == legacy) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(files)
}

fn uses_legacy(legacy: &Path) -> io::Result<bool> {
    match legacy.metadata() {
        Ok(meta) if meta.is_file() => Ok(meta.len() > 0),
        Ok(_) => Err(io::ErrorKind::InvalidData.into()),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Where the person's own Claude Code config sits: `.claude.json` and `settings.json` in the
/// folder `CLAUDE_CONFIG_DIR` names where the person's environment sets it, as Claude Code reads
/// them, else `.claude.json` in the home folder and `settings.json` in its `.claude` folder; the
/// config file is `.claude-custom-oauth.json` where the environment sets
/// `CLAUDE_CODE_CUSTOM_OAUTH_URL`, and a non-empty legacy `.config.json` in that config folder is
/// read in place of either.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct ClaudePersonConfigFiles {
    /// The file of the `user` and per-project servers.
    pub(crate) person_config: PathBuf,
    /// The user settings file.
    pub(crate) user_settings: PathBuf,
}

impl ClaudePersonConfigFiles {
    /// Select the same active files without letting an installation check open a WSL share.
    pub(crate) async fn for_update(source: UpdateSource<'_>) -> io::Result<Self> {
        select_person_paths(source.data, source.login, source.home, true).await
    }

    /// Keep the selected legacy or current file in force through the final write.
    pub(super) async fn edit_file(&self, data: &Path) -> io::Result<ConfigFile> {
        let legacy = self.user_settings.with_file_name(LEGACY_PERSON_CONFIG_FILE);
        ConfigFile::personal(&self.person_config, data, Some(legacy)).await
    }

    /// The config seen by the person's process where the session works.
    pub(crate) async fn for_process(
        sources: &crate::session::establishment::spawn_sources::ClaudeSpawnSources,
        guest: Option<&GuestHome>,
        environment: Option<&[(String, String)]>,
    ) -> io::Result<Self> {
        if let Some(guest) = guest {
            let environment = environment.unwrap_or(&guest.environment);
            let rules = PathRules::Posix;
            let profile = ConfigProfile::in_environment(environment, rules);
            let files: Self = Request::PersonalConfig(profile)
                .send(&sources.spawner, guest)
                .await
                .map_err(io::Error::other)?;
            let places = claude_profile_places(environment, rules, &guest.user_home);
            let name_at = |parent: &Path, name: &str| {
                let parent = parent.to_str().ok_or(io::ErrorKind::InvalidData)?;
                Ok::<_, io::Error>(PathBuf::from(rules.join(parent, name)))
            };
            let user = name_at(&places.config_folder, CLAUDE_USER_SETTINGS_FILE)?;
            let legacy = name_at(&places.config_folder, LEGACY_PERSON_CONFIG_FILE)?;
            let current = name_at(&places.config_file_folder, &profile.file_name())?;
            if files.user_settings.as_os_str() != user.as_os_str()
                || (files.person_config.as_os_str() != current.as_os_str()
                    && files.person_config.as_os_str() != legacy.as_os_str())
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let host_path = |path: &Path| {
                let host = guest.host_path(path);
                let process = sidekicks_platforms::wsl::process_path(&host);
                if Path::new(&process).as_os_str() != path.as_os_str() {
                    return Err(io::Error::from(io::ErrorKind::InvalidData));
                }
                Ok(host)
            };
            return Ok(Self {
                person_config: host_path(&files.person_config)?,
                user_settings: host_path(&files.user_settings)?,
            });
        }
        let login;
        let environment = if let Some(environment) = environment {
            environment
        } else {
            login = sources.base_environment.snapshot();
            &login
        };
        check_person_paths(&sources.data_folder, environment, &sources.home_folder).await
    }

    /// The person's files as a Claude Code process started in `environment` on `home` reads them,
    /// in the folder `CLAUDE_CONFIG_DIR` names, else in `home`: the config file as Claude Code
    /// picks it, a non-empty `.config.json` in the config folder over the `.claude.json` beside
    /// it, which takes the custom sign-in suffix where `CLAUDE_CODE_CUSTOM_OAUTH_URL` holds
    /// anything.
    pub(crate) async fn resolve(environment: &[(String, String)], home: &Path) -> Self {
        let places = claude_profile_places(environment, PathRules::NATIVE, home);
        let person_config_file =
            ConfigProfile::in_environment(environment, PathRules::NATIVE).file_name();
        let ClaudeConfigPlaces {
            config_folder,
            config_file_folder,
        } = places;
        let person_config = config_file_folder.join(&person_config_file);
        let legacy_config = config_folder.join(LEGACY_PERSON_CONFIG_FILE);
        let is_legacy_read = tokio::fs::metadata(&legacy_config)
            .await
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
        Self {
            person_config: if is_legacy_read {
                legacy_config
            } else {
                person_config
            },
            user_settings: config_folder.join(CLAUDE_USER_SETTINGS_FILE),
        }
    }
}
