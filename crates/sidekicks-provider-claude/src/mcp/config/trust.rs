//! Attaching a project grants trust in Claude Code's account homes. Use the main checkout or
//! plain folder the person attached, never a parent inferred from the current file system.

use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_platforms::PathRules;
use sidekicks_provider::account::credential_home::home_path;
use sidekicks_provider::driver::mcp_server::write::{McpServerWriteOutcome, McpServerWriteRefusal};
use sidekicks_std::settle_all::settle_all;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workspace::project::records::{
    ProjectReadError, read_detached_roots_on, read_roots_on,
};
use tokio::time::Instant;

use super::edit::{
    ACCOUNT_CONFIG_WAIT, CONFIG_EDIT_TRIES, ClaudeSwitchChange, edit_claude_project_switch_offs,
    edit_locked,
};
use super::observe::observed_entry;
use super::person::{ConfigProfile, check_person_paths};
use super::publication::SwitchSource;
use super::{ConfigFile, PROJECTS_MEMBER, read_checked_config};
use crate::session::conversation_home::check_local_home;

/// Claude Code's own answer to the trust dialog in a project's config.
pub(crate) const TRUST_MEMBER: &str = "hasTrustDialogAccepted";

/// The complete trust decision for one launch or project change. The account's own
/// service applies it to the profile Claude Code reads on that disk.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum ProjectChange {
    /// Verify both sides of a switch copy before reading any server declarations.
    Inspect,
    /// Carry one project's disabled servers into the account folder.
    Switches {
        /// The original personal selection. Resolve its project again on this disk.
        source: SwitchSource,
        /// Server names only, never connection details.
        names: Vec<String>,
    },
    /// Explicit attachments and detachments on one disk.
    Trust(Vec<(PathBuf, bool)>),
}

impl ProjectChange {
    /// Apply one change in the service that owns the disk. Only a background refresh may
    /// skip an absent account. Launches must have a usable account before they proceed.
    pub(crate) async fn apply(
        &self,
        data: &Path,
        account: &ProviderAccountId,
        profile: Option<ConfigProfile>,
        login: &[(String, String)],
        home: &Path,
    ) -> io::Result<()> {
        let folder = home_path(data, account);
        if !check_local_home(data, &folder).await? {
            return if profile.is_none() && matches!(self, Self::Trust(_)) {
                Ok(())
            } else {
                Err(io::ErrorKind::NotFound.into())
            };
        }
        let person = check_person_paths(data, login, home).await?;
        let profile =
            profile.unwrap_or_else(|| ConfigProfile::in_environment(login, PathRules::NATIVE));
        let (mut file, others) = profile.checked_files(data, account).await?;
        match self {
            Self::Inspect => Ok(()),
            Self::Switches { source, names } => {
                source.bind_mirror(data, &person, &mut file).await?;
                match edit_claude_project_switch_offs(&file, ClaudeSwitchChange::Mirror(names))
                    .await
                {
                    McpServerWriteOutcome::Applied { .. } => Ok(()),
                    McpServerWriteOutcome::Refused(reason) => Err(io::Error::other(format!(
                        "Claude Code refused the project switches: {reason:?}"
                    ))),
                    McpServerWriteOutcome::Unknown { .. } => Err(io::Error::other(
                        "Claude Code's switch update did not finish",
                    )),
                }
            }
            Self::Trust(decisions) if decisions.is_empty() => Ok(()),
            Self::Trust(decisions) => {
                // A running session can still use an earlier profile after a host change.
                let mut results = Vec::new();
                for path in std::iter::once(file).chain(others) {
                    results.push(edit_project_trust(&path, decisions).await);
                }
                settle_all(results, "updating Claude Code project trust")
                    .map(drop)
                    .map_err(io::Error::other)
            }
        }
    }
}

/// Read the active and detached folders from one snapshot. The main checkout and plain
/// attached folders are stored as canonical roots. Never infer trust in an ancestor.
pub(crate) struct ProjectTrust {
    roots: Vec<(PathBuf, Option<WslPlace>, bool)>,
}

impl ProjectTrust {
    /// Read a fresh snapshot under the same lock as its application.
    pub(crate) async fn read(pool: &DatabaseReadPool) -> io::Result<Self> {
        pool.read(ReadLength::Short, |connection| {
            let snapshot = connection.unchecked_transaction()?;
            let attached = read_roots_on(&snapshot, None)?;
            let detached = read_detached_roots_on(&snapshot)?;
            snapshot.commit()?;
            let roots = attached
                .into_iter()
                .map(|root| (root.canonical_root, root.place, true))
                .chain(
                    detached
                        .into_iter()
                        .map(|root| (root.canonical_root, root.place, false)),
                )
                .map(|(path, place, trust)| {
                    let guest = sidekicks_workspace::wsl::distribution_place(place.as_ref());
                    (path, guest.cloned(), trust)
                })
                .collect();
            Ok::<_, ProjectReadError>(Self { roots })
        })
        .await
        .map_err(io::Error::other)
    }

    /// A distribution receives only its own paths, in its own spelling.
    pub(crate) fn for_place(&self, place: Option<&WslPlace>) -> io::Result<ProjectChange> {
        let rules = place.map_or(PathRules::NATIVE, |_| PathRules::Posix);
        let mut decisions = Vec::new();
        for (path, owner, trust) in &self.roots {
            if owner.as_ref() != place {
                continue;
            }
            let path = if let Some(shared) = sidekicks_platforms::distribution_of(path) {
                if place
                    .is_none_or(|place| !place.distro.as_str().eq_ignore_ascii_case(&shared.distro))
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                PathBuf::from(shared.linux_path)
            } else {
                path.clone()
            };
            if !path
                .to_str()
                .is_some_and(|path| rules.names_complete_location(path))
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            decisions.push((path, *trust));
        }
        Ok(ProjectChange::Trust(decisions))
    }
}

// Compare the projects object under the lock so one attach, move or detach takes one write
// without replacing a change Claude Code made since the read.
async fn edit_project_trust(path: &ConfigFile, decisions: &[(PathBuf, bool)]) -> io::Result<()> {
    let deadline = Instant::now() + ACCOUNT_CONFIG_WAIT;
    let keys = [PROJECTS_MEMBER.to_owned()];
    for _try in 0..CONFIG_EDIT_TRIES {
        let config = read_checked_config(path).await?;
        let held = config.as_ref().and_then(|value| value.get(PROJECTS_MEMBER));
        let mut projects = match held {
            None => Map::new(),
            Some(Value::Object(projects)) => projects.clone(),
            Some(_) => return Err(io::Error::other("Claude Code's projects are not an object")),
        };
        for (root, trust) in decisions {
            let key = root
                .to_str()
                .ok_or_else(|| io::Error::other("invalid project path"))?;
            if *trust {
                let record = projects
                    .entry(key)
                    .or_insert_with(|| Value::Object(Map::new()));
                let entry = record
                    .as_object_mut()
                    .ok_or_else(|| io::Error::other("invalid Claude Code project entry"))?;
                entry.insert(TRUST_MEMBER.to_owned(), Value::Bool(true));
            } else if let Some(entry) = projects.get_mut(key).and_then(Value::as_object_mut)
                && entry.get(TRUST_MEMBER) == Some(&Value::Bool(true))
            {
                entry.remove(TRUST_MEMBER);
                if entry.is_empty() {
                    projects.remove(key);
                }
            }
        }
        if held.map_or(projects.is_empty(), |value| {
            value.as_object() == Some(&projects)
        }) {
            return Ok(());
        }
        let before = observed_entry(held);
        match edit_locked(
            path,
            &keys,
            Value::Object(projects),
            Some(&before),
            deadline,
            || (),
        )
        .await
        {
            McpServerWriteOutcome::Applied { .. } => return Ok(()),
            McpServerWriteOutcome::Refused(
                McpServerWriteRefusal::ConfigFileChanged | McpServerWriteRefusal::EntryChanged,
            ) => {}
            McpServerWriteOutcome::Refused(reason) => {
                return Err(io::Error::other(format!(
                    "Claude Code project trust update refused: {reason:?}"
                )));
            }
            McpServerWriteOutcome::Unknown { .. } => {
                return Err(io::Error::other(
                    "Claude Code project trust update did not finish",
                ));
            }
        }
    }
    Err(io::Error::other(
        "Claude Code's config kept changing during the trust update",
    ))
}
