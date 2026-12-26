//! Relocate only the paths the restored store uses. The same Linux path may refer to two
//! different accounts in two distributions, so every rewrite follows the row's place.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension as _};
use sidekicks_contracts::daemon::backup::{BACKUP_HOME_FILE_NAME, BackupKeptDistributionPart};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::machine::settings::{
    ProviderCommandPathValues, ProviderCommandPaths, StoredMachineSettings,
    parse_machine_settings_file,
};
use sidekicks_contracts::place::{Place, WslPlace};
use sidekicks_platforms::PathRules;
use sidekicks_platforms::wsl::{self, InstalledRuntime};
use sidekicks_recovery::database_file::restore::{
    LiveDatabase, RestoreAccount, check_restore_path,
};
use sidekicks_std::file::atomic_write::write_and_flush;
use sidekicks_store::data_folder::data_folder;
use sidekicks_workflow::runs::deletion::restore_local_removals;

use super::accounts::{self, GuestAccount};
use crate::daemon::backup::run::BACKUP_FILE_MODE;

const PLACE: &str = "json_extract(nullif(place, ''), '$.distro')";
const SESSION: &str = "(SELECT json_extract(s.place, '$.distro') FROM sessions s
                       WHERE s.id = session_id)";
const MOUNT: &str = "(SELECT json_extract(m.place, '$.distro') FROM repo_mounts m
                     WHERE m.id = repo_mount_id)";
const BINDING: &str = "(SELECT json_extract(s.place, '$.distro') FROM sessions s
                       WHERE s.id = COALESCE(
                         (SELECT r.session_id FROM runs r WHERE r.run_id = runtime_bindings.run_id),
                         (SELECT c.session_id FROM run_execution_contexts c
                           WHERE c.run_id = runtime_bindings.run_id),
                         (SELECT e.session_id FROM session_events e
                           WHERE e.run_id = runtime_bindings.run_id LIMIT 1)))";
const CHECKPOINT: &str = "(SELECT json_extract(s.place, '$.distro') FROM session_checkpoints c
                           JOIN sessions s ON s.id = c.session_id WHERE c.checkpoint_id = ";

// Every name here is a schema identifier. None comes from the backup.
const PATHS: &[(&str, &[&str], &str)] = &[
    ("projects", &["folder_path", "clone_staging_folder"], PLACE),
    ("project_clone_requests", &["parent_folder"], PLACE),
    ("repo_mounts", &["local_path", "canonical_root"], PLACE),
    ("sessions", &["pending_working_folder"], PLACE),
    ("session_create_requests", &["directory"], SESSION),
    ("session_convert_requests", &["working_tree"], SESSION),
    ("workspaces", &["fs_root"], MOUNT),
    ("worktrees", &["fs_root"], MOUNT),
    (
        "removed_worktrees",
        &[
            "original_path",
            "kept_path",
            "record_folder",
            "restoring_to",
            "restoring_record",
        ],
        "(SELECT json_extract(m.place, '$.distro') FROM repo_mounts m WHERE m.id = mount_id)",
    ),
    (
        "run_execution_contexts",
        &["execution_root", "checkout_root", "git_common_dir"],
        SESSION,
    ),
    ("checkpoint_shadows", &["path", "clone_path"], SESSION),
    ("checkpoint_volume_folders", &["folder"], SESSION),
    ("checkpoint_owed_folders", &["folder"], PLACE),
    ("checkpoint_commands", &["git_common_dir"], MOUNT),
    ("agent_definitions", &["source_path"], "distro"),
    ("skill_records", &["source_path"], "place"),
    ("provider_accounts", &["credential_home_path"], "NULL"),
    (
        "provider_place_readings",
        &["command_path", "resolved_path"],
        PLACE,
    ),
    ("artifact_manifests", &["workspace_path"], SESSION),
    (
        "git_folder_start_records",
        &["git_common_folder", "path"],
        "NULL",
    ),
    (
        "mcp_server_bindings",
        &["scope_ref"],
        "nullif(scope_place, '')",
    ),
    (
        "mcp_tool_overrides",
        &["scope_ref"],
        "nullif(scope_place, '')",
    ),
    (
        "mcp_mutation_receipts",
        &["scope_ref"],
        "nullif(scope_place, '')",
    ),
    (
        "mcp_project_server_switches",
        &["scope_ref"],
        "nullif(scope_place, '')",
    ),
];

/// The locally selected targets for a single generation.
pub(super) struct Locations {
    pub(super) settings: Option<PathBuf>,
    pub(super) accounts: Vec<RestoreAccount>,
    pub(super) kept: Vec<BackupKeptDistributionPart>,
}

/// A locally recorded installation may no longer be available for restoration.
pub(super) struct GuestLocations {
    pub(super) installed: HashMap<WslPlace, InstalledRuntime>,
    pub(super) kept: Vec<BackupKeptDistributionPart>,
}

/// Rewrites the staged database only. A missing distribution keeps its original paths.
pub(super) fn restore(
    store: &Connection,
    live: LiveDatabase,
    backup: &Path,
    home: &Path,
    inspect: impl FnOnce(
        &HashMap<String, GuestAccount>,
    ) -> Result<GuestLocations, Box<dyn Error + Send + Sync>>,
    settings_copy: Option<&Path>,
    staged: &Path,
) -> Result<Locations, Box<dyn Error + Send + Sync>> {
    let origin = backup.join(BACKUP_HOME_FILE_NAME);
    check_restore_path(backup, &origin)?;
    let previous: String = serde_json::from_slice(&fs::read(origin)?)?;
    let current = home
        .to_str()
        .ok_or("the destination home folder is not text")?;
    let mut settings = settings_copy
        .map(
            |copy| -> Result<StoredMachineSettings, Box<dyn Error + Send + Sync>> {
                let file = serde_json::from_slice(&fs::read(copy)?)?;
                Ok(parse_machine_settings_file(file)?)
            },
        )
        .transpose()?;
    let mut changed = false;
    let transaction = store.unchecked_transaction()?;
    transaction.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
    changed |= rewrite(&transaction, &previous, current, None, settings.as_mut())?;
    let (accounts, guests) = accounts::prepare(&transaction, &data_folder(home), &live)?;
    if matches!(&live, LiveDatabase::Damaged) {
        tracing::warn!("the damaged local registry cannot supply pending workflow removals");
    }
    restore_local_removals(&transaction, live.reader())?;
    if let LiveDatabase::Open(reader) = live {
        reader.close().map_err(|(_, error)| error)?;
    }
    // A distribution's first verified launch can establish a new local installation.
    let GuestLocations { installed, kept } = inspect(&guests)?;
    for (place, runtime) in &installed {
        if kept.iter().any(|part| part.distro == place.distro) {
            continue;
        }
        let name = place.distro.as_str();
        let previous: Option<String> = transaction
            .query_row(
                "SELECT home FROM wsl_runtimes WHERE distro = ?1",
                [name],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(previous) = previous {
            // Projects and commands follow the person's login. Only managed files follow
            // the service when the destination has a separate guest profile.
            let old_login = wsl::login_home(&previous);
            let new_login = wsl::login_home(&runtime.home);
            changed |= rewrite(
                &transaction,
                old_login,
                new_login,
                Some(name),
                settings.as_mut(),
            )?;
            let relocated = format!("{new_login}{}", &previous[old_login.len()..]);
            changed |= rewrite(
                &transaction,
                &wsl::data_path(&relocated),
                &wsl::data_path(&runtime.home),
                Some(name),
                settings.as_mut(),
            )?;
        }
    }
    // Preserve installations on the destination even if no restored session uses them.
    // Never import the source computer's runtime ownership records.
    transaction.execute("DELETE FROM wsl_runtimes", [])?;
    for (place, runtime) in installed {
        transaction.execute(
            "INSERT INTO wsl_runtimes (distro, version, digest, home) VALUES (?1, ?2, ?3, ?4)",
            (
                place.distro.as_str(),
                runtime.version.as_str(),
                runtime.digest.as_str(),
                runtime.home,
            ),
        )?;
    }
    transaction.commit()?;
    let settings = if changed && let Some(settings) = settings {
        let path = staged.with_extension("settings");
        write_and_flush(
            &path,
            &serde_json::to_vec_pretty(&settings)?,
            BACKUP_FILE_MODE,
        )?;
        Some(path)
    } else {
        None
    };
    Ok(Locations {
        settings,
        accounts,
        kept,
    })
}

fn rewrite(
    store: &Connection,
    old: &str,
    new: &str,
    distro: Option<&str>,
    settings: Option<&mut StoredMachineSettings>,
) -> Result<bool, Box<dyn Error + Send + Sync>> {
    let rules = if distro.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    if old == new || !rules.is_absolute(old) || !rules.is_absolute(new) {
        return Ok(false);
    }
    let parameters = (old, new, distro, rules.separator().to_string());
    let change = |table: &str, column: &str, owner: &str| -> rusqlite::Result<()> {
        let sql = format!(
            "UPDATE {table} SET {column} = ?2 || substr({column}, length(?1) + 1)
             WHERE {owner} IS ?3 AND substr({column}, 1, length(?1)) = ?1
               AND substr({column}, length(?1) + 1, 1) IN ('', '/', ?4)"
        );
        store.execute(&sql, parameters.clone())?;
        Ok(())
    };
    for &(table, columns, owner) in PATHS {
        for column in columns {
            change(table, column, owner)?;
        }
    }
    for (table, columns) in [
        ("checkpoint_versions", &["path", "parent_real_path"][..]),
        ("checkpoint_uncaptured_turns", &["left_in"][..]),
    ] {
        for column in columns {
            change(
                table,
                column,
                &format!("{CHECKPOINT}{table}.checkpoint_id)"),
            )?;
        }
    }
    for (table, column, field, owner) in [
        ("repo_mounts", "metadata", "commonDir", PLACE),
        ("workspaces", "metadata", "boundRoot", MOUNT),
        ("workspaces", "metadata", "checkoutRoot", MOUNT),
        (
            "left_conversations",
            "runtime_metadata",
            "conversationHome",
            SESSION,
        ),
        (
            "runtime_bindings",
            "runtime_metadata",
            "conversationHome",
            BINDING,
        ),
        (
            "runtime_bindings",
            "spawn_config",
            "resolvedExecutablePath",
            BINDING,
        ),
    ] {
        let value = format!("json_extract({column}, '$.{field}')");
        store.execute(
            &format!(
                "UPDATE {table} SET {column} = json_set({column}, '$.{field}',
                 ?2 || substr({value}, length(?1) + 1))
             WHERE {owner} IS ?3 AND substr({value}, 1, length(?1)) = ?1
               AND substr({value}, length(?1) + 1, 1) IN ('', '/', ?4)"
            ),
            parameters.clone(),
        )?;
    }
    for (table, column, owner, member) in [
        ("sessions", "added_folders", PLACE, Some("path")),
        ("checkpoint_commands", "ignored_folders", MOUNT, None),
    ] {
        let path = if member.is_some() {
            "json_extract(value, '$.path')"
        } else {
            "value"
        };
        let replacement = format!("?2 || substr({path}, length(?1) + 1)");
        let item = if let Some(member) = member {
            format!("json_set(value, '$.{member}', {replacement})")
        } else {
            replacement
        };
        let array = format!(
            "CASE WHEN substr({path}, 1, length(?1)) = ?1
                    AND substr({path}, length(?1) + 1, 1) IN ('', '/', ?4)
                  THEN {item} ELSE value END"
        );
        let expression = if member.is_some() {
            format!("json({array})")
        } else {
            array
        };
        store.execute(
            &format!(
                "UPDATE {table} SET {column} =
                 (SELECT json_group_array({expression}) FROM json_each({column}))
             WHERE {owner} IS ?3 AND json_array_length({column}) > 0"
            ),
            parameters.clone(),
        )?;
    }
    let Some(settings) = settings.map(|stored| &mut stored.settings) else {
        return Ok(false);
    };
    let mut changed = false;
    let mut relocate = |path: &mut FilesystemPath| -> Result<(), Box<dyn Error + Send + Sync>> {
        if let Some(suffix) = path.as_str().strip_prefix(old)
            && (suffix.is_empty() || suffix.starts_with(|character| rules.is_separator(character)))
        {
            *path = FilesystemPath::new(format!("{new}{suffix}"))?;
            changed = true;
        }
        Ok(())
    };
    if distro.is_none()
        && let Some(folder) = &mut settings.backup.folder
    {
        relocate(folder)?;
    }
    let mut commands = std::mem::take(&mut settings.provider_command_paths).into_map();
    for paths in commands.values_mut() {
        let mut entries = paths.as_slice().to_vec();
        for command in &mut entries {
            let owner = match &command.place {
                Some(Place::Wsl(place)) => Some(place.distro.as_str()),
                Some(Place::Windows(_)) | None => None,
            };
            if owner == distro {
                relocate(&mut command.path)?;
            }
        }
        *paths =
            ProviderCommandPaths::new(entries).expect("relocating paths preserves their count");
    }
    settings.provider_command_paths = ProviderCommandPathValues::new(commands)
        .expect("relocating paths preserves the provider keys");
    Ok(changed)
}
