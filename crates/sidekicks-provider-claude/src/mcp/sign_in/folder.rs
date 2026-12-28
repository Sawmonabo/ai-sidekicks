//! The isolated, hook-free process used for a load reading and a provider login.
//! Only an explicitly requested remote entry and its referenced settings reach this folder.

use serde_json::{Map, Value, json};
use sidekicks_platforms::{LeftoverSweep, PathRules, replace_file_atomically};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::McpServerAddressRead;
use sidekicks_provider::driver::mcp_server::sign_in_folder::SignInFolder;
use sidekicks_provider::spawn_environment::remove_environment_names;
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_store::database::stored_column::StoredJsonFault;

use super::{
    ClaudeMcpSignInSources, ClaudeMcpSignInStart, ClaudeSignInError, KeychainItemRemoval,
    SIGN_IN_FOLDER_NAME_BYTES, SIGN_IN_KEYCHAIN_ACCOUNT_FILE, SIGN_IN_SERVERS_FILE, sign_in_parent,
};
use crate::account::credentials::claude_keychain_account;
use crate::lifecycle::internal;
use crate::mcp::config::{HEADERS_MEMBER, MCP_SERVERS_MEMBER, URL_MEMBER};
use crate::mcp::variables::sign_in_settings;
use crate::session::rules::CLAUDE_USER_SETTINGS_FILE;
use crate::session::settings_file::{SetupFile, read_setup_file};
use crate::spawn::environment::{CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES, ClaudeProcessHome};

pub(super) struct Prepared {
    pub(super) start: ClaudeMcpSignInStart,
    pub(super) keychain: KeychainItemRemoval,
    pub(super) folder: SignInFolder,
}

pub(super) async fn prepare(
    sources: &ClaudeMcpSignInSources<'_>,
    request: &McpServerAddressRead,
    servers: &Map<String, Value>,
) -> Result<Prepared, DriverError> {
    let driver = sources.driver;
    let data = &driver.sources.data_folder;
    let guest = sources.guest.as_deref();
    let inject = sources.injects_entries();
    let contents = if inject {
        json!({MCP_SERVERS_MEMBER:servers}).to_string()
    } else {
        String::new()
    };
    let folder = SignInFolder::make(
        &sign_in_parent(data),
        SIGN_IN_FOLDER_NAME_BYTES,
        SIGN_IN_SERVERS_FILE,
        contents,
    )
    .await
    .map_err(ClaudeSignInError::FolderUnmade)?;
    let process_path = |path: &std::path::Path| match guest {
        Some(guest) => guest.mounted_path(data, path).map_err(internal),
        None => Ok(path.to_owned()),
    };
    let working = process_path(folder.path())?;
    let mut environment = driver.sources.read_environment_with_rows(
        guest,
        ClaudeProcessHome::Throwaway { folder: &working },
        &request.every_project_rows,
        &request.project_rows,
    )?;
    let rules = guest.map_or(PathRules::NATIVE, |_| PathRules::Posix);
    remove_environment_names(
        &mut environment,
        &CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES,
        rules,
    );
    let storage = if guest.is_some() {
        // The guest writes this same folder under its mount spelling. All file and watch
        // operations in the daemon use its original native name.
        driver.sign_in_environment(folder.path(), &[], &[])?
    } else {
        environment.clone()
    };
    tokio::fs::write(
        folder.path().join(SIGN_IN_KEYCHAIN_ACCOUNT_FILE),
        claude_keychain_account(&storage),
    )
    .await
    .map_err(internal)?;
    if servers
        .values()
        .filter_map(Value::as_object)
        .any(super::address::requires_report)
    {
        settings(sources, request, servers, folder.path()).await?;
    }
    let start = ClaudeMcpSignInStart {
        environment,
        provider_account_id: request.provider_account_id.clone(),
        guest: sources.guest.clone(),
        folder: working,
        servers_file: inject
            .then(|| process_path(&folder.path().join(SIGN_IN_SERVERS_FILE)))
            .transpose()?,
    };
    Ok(Prepared {
        start,
        keychain: KeychainItemRemoval {
            credentials: driver.credentials.clone(),
            environment: storage,
            is_armed: true,
        },
        folder,
    })
}

async fn settings(
    sources: &ClaudeMcpSignInSources<'_>,
    request: &McpServerAddressRead,
    servers: &Map<String, Value>,
    folder: &std::path::Path,
) -> Result<(), DriverError> {
    let Some(account) = request.provider_account_id.as_ref() else {
        return Ok(());
    };
    let driver = &sources.driver.sources;
    let mut host = None;
    let path = if let Some(guest) = sources.guest.as_ref() {
        guest
            .check_running_account_home(&driver.spawner, &crate::DESCRIPTOR, account)
            .await?;
        let account = guest
            .account
            .as_ref()
            .ok_or_else(|| internal(std::io::Error::from(std::io::ErrorKind::NotFound)))?;
        guest.host_path(&account.local)
    } else {
        let folders = driver.account_folders(account).await?;
        folders.verify().await.map_err(internal)?;
        let path = folders.configuration_folder.clone();
        host = Some(folders);
        path
    };
    let data = read_within_ceiling(&path.join(CLAUDE_USER_SETTINGS_FILE), |file| {
        read_setup_file(file, SetupFile::Isolated)
    })
    .await
    .none_if_missing()
    .map_err(internal)?;
    if let Some(folders) = host {
        folders.verify().await.map_err(internal)?;
    } else if let Some(guest) = sources.guest.as_ref() {
        guest
            .check_running_account_home(&driver.spawner, &crate::DESCRIPTOR, account)
            .await?;
    }
    let Some(data) = data else { return Ok(()) };
    let parsed: Value = serde_json::from_slice(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data))
        .map_err(|error| {
            internal(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                StoredJsonFault::from(error),
            ))
        })?;
    let Some(values) = parsed.get("env").and_then(Value::as_object) else {
        return Ok(());
    };
    let denied = |key: &str| {
        driver
            .reserved_names
            .names()
            .iter()
            .chain(&CLAUDE_SIGN_IN_AND_ROUTING_VARIABLES)
            .any(|name| name.eq_ignore_ascii_case(key))
    };
    let mut allowed = Map::new();
    for server in servers.values() {
        let headers = server
            .get(HEADERS_MEMBER)
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(Map::values);
        for value in server
            .get(URL_MEMBER)
            .into_iter()
            .chain(headers)
            .filter_map(Value::as_str)
        {
            for (key, text) in sign_in_settings(value, values) {
                if !denied(key) {
                    allowed.insert(key.to_owned(), Value::String(text.to_owned()));
                }
            }
        }
    }
    if !allowed.is_empty() {
        let file = folder.join(CLAUDE_USER_SETTINGS_FILE);
        let contents = json!({"env":allowed}).to_string();
        tokio::task::spawn_blocking(move || {
            replace_file_atomically(&file, contents.as_bytes(), 0o600, LeftoverSweep::Unswept)
        })
        .await
        .map_err(internal)?
        .map_err(internal)?;
    }
    Ok(())
}
