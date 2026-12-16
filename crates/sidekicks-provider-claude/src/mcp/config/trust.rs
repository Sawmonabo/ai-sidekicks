//! Attaching a project grants trust in Claude Code's account homes. Use the main checkout or
//! plain folder the person attached, never a parent inferred from the current file system.

use std::io;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};
use sidekicks_contracts::place::Place;
use sidekicks_provider::account::credential_home::is_account_home;
use sidekicks_provider::driver::mcp_server::write::{McpServerWriteOutcome, McpServerWriteRefusal};
use sidekicks_std::file::real_location::{resolve_real_location, resolve_real_path};
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_workspace::project::records::{
    ProjectReadError, read_detached_roots_on, read_roots_on,
};
use tokio::time::Instant;

use super::edit::{ACCOUNT_CONFIG_WAIT, CONFIG_EDIT_TRIES, edit_locked};
use super::observe::observed_entry;
use super::{ClaudePersonConfigFiles, PROJECTS_MEMBER, read_json_value};
use crate::spawn::environment::ClaudeConfigPlaces;

/// Claude Code's own answer to the trust dialog in a project's config.
pub(crate) const TRUST_MEMBER: &str = "hasTrustDialogAccepted";

/// Applies the current trust decisions to one account, leaving every unrelated project and
/// setting alone. Fails if the account path escapes the app or the read or edit fails.
pub(crate) async fn sync_claude_project_trust(
    pool: &DatabaseReadPool,
    data_folder: &Path,
    home: &Path,
    environment: &[(String, String)],
) -> io::Result<()> {
    if !is_account_home(data_folder, home) {
        return Err(io::Error::other(
            "Claude Code's config is outside the account homes",
        ));
    }
    let decisions = pool
        .read(ReadLength::Short, |connection| {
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
                );
            // This account home is native. A path in another distribution belongs to its own home.
            Ok::<_, ProjectReadError>(
                roots
                    .filter_map(|(path, place, trust)| {
                        (!matches!(place, Some(Place::Wsl(_)))).then_some((path, trust))
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .await
        .map_err(io::Error::other)?;
    if decisions.is_empty() || !tokio::fs::try_exists(home).await? {
        return Ok(());
    }
    let real_data = resolve_real_path(data_folder).await?;
    let expected_home = real_data.join(home.strip_prefix(data_folder).map_err(io::Error::other)?);
    let account_config = ClaudePersonConfigFiles::resolve_in(
        environment,
        ClaudeConfigPlaces {
            config_folder: home.to_path_buf(),
            config_file_folder: home.to_path_buf(),
        },
    )
    .await
    .person_config;
    let resolved = resolve_real_location(&account_config).await?;
    let file_name = account_config
        .file_name()
        .expect("the config has a file name");
    if resolved != expected_home.join(file_name) {
        return Err(io::Error::other(
            "Claude Code's config links outside its account home",
        ));
    }
    edit_project_trust(&account_config, &resolved, &decisions).await
}

// Compare the projects object under the lock so one attach, move or detach takes one write
// without replacing a change Claude Code made since the read.
async fn edit_project_trust(
    path: &Path,
    file: &Path,
    decisions: &[(PathBuf, bool)],
) -> io::Result<()> {
    let deadline = Instant::now() + ACCOUNT_CONFIG_WAIT;
    let keys = [PROJECTS_MEMBER.to_owned()];
    for _try in 0..CONFIG_EDIT_TRIES {
        let config = read_json_value(file).await?;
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
            file,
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
            McpServerWriteOutcome::Unknown => {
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
