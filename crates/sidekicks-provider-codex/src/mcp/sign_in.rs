//! Use a selected account for native sign-ins. A daemon sign-in through Codex's own
//! client takes the credentials from a private service. An owner-issued client can
//! ask the same kind of service for just its redirect, without opening a browser.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::config::{McpServerAddress, McpServerConfigView};
use sidekicks_contracts::mcp::server::{McpServerBindingRef, McpServerName};
use sidekicks_contracts::place::WslPlace;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{
    BEARER_TOKEN_TYPE, McpServerAddressRead, McpServerAddressReading, McpSignInEntry,
    McpSignInEntryReading, McpSignInPurpose, McpSignInSelection, NoPersonServerEntry,
    ProviderSignInFailure, ProviderSignInTakeover, ProviderSignInTakeoverRequest,
};
use sidekicks_provider::driver::error_causes::provider_failure_refusal;
use sidekicks_provider::driver::mcp_server::address::{McpSignInEndpoint, names_server_at};
use sidekicks_provider::driver::mcp_server::read::{McpServerSignInSettings, binding_project};
use sidekicks_provider::driver::mcp_server::write::ENTRY_SWITCH_MEMBER;
use sidekicks_provider::driver::saved_secret::{read_optional_secret, read_secret};
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::missing_entry::MissingEntry as _;
use tokio::sync::OnceCell;
use tokio::sync::oneshot;
use url::Url;

use self::callback::{CodexCallbackSettings, reported_callback};
use self::login_failure::read_codex_login_failure;
use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD, MCP_SERVER_OAUTH_LOGIN_METHOD,
    McpServerOauthClientRegistration, McpServerOauthLoginParams,
};
use crate::config_read::read_codex_config;
use crate::mcp::config::plugins::{CodexPluginServer, read_plugin_server_entries};
use crate::mcp::config::server_entry::{
    URL_MEMBER, owner_client_id, read_codex_server_entry, read_owner_client_secret,
};
use crate::service::registry::CodexServiceRegistry;
use crate::service::registry::personal_folder::read::PersonalFolderRead;
use crate::service::supervisor::CodexService;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::toml_input::TomlInput;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};
use crate::transport::login_notices::{LoginNotice, LoginNotices};

mod callback;
mod login_failure;
mod native;

/// The setting naming where Codex keeps the sign-ins it saves for MCP servers, and the value that
/// keeps them in a file under its home.
const CREDENTIALS_STORE_SETTING: (&str, &str) = ("mcp_oauth_credentials_store", "file");

/// The file under its home Codex saves MCP sign-ins in when told to keep them in a file.
pub(crate) const CODEX_CREDENTIALS_FILE: &str = ".credentials.json";

/// The prefix Codex gives the saved name of a server whose own name starts with one of its
/// reserved prefixes.
const CODEX_LOCAL_NAME_PREFIX: &str = "local:";

/// How long past the sign-in's lifetime the wait for Codex's own end of the login runs, since
/// Codex ends a login that outlived its timeout itself.
const COMPLETION_MARGIN: Duration = Duration::from_secs(10);

/// Why a sign-in through Codex's own client did not answer credentials. No case carries a
/// credential value.
#[derive(Debug, thiserror::Error)]
pub(crate) enum CodexSignInError {
    /// The sign-in's own folder or its settings file could not be made.
    #[error("the folder Codex's MCP sign-in runs in could not be made")]
    FolderUnmade(#[source] Box<dyn Error + Send + Sync>),
    /// The login's reply named no authorization address Codex's own client could open.
    #[error("Codex's MCP login reply could not be read")]
    LoginReplyUnreadable,
    /// The caller stopped waiting for the authorization address.
    #[error("the MCP sign-in's caller was gone before the browser opened")]
    CallerGone,
    /// The login passed its lifetime with no end from Codex.
    #[error("the MCP sign-in through Codex did not finish in time")]
    Unfinished,
    /// Codex ended the login without a sign-in.
    #[error("Codex's MCP sign-in failed: {failure}")]
    Failed {
        /// Why, as the driver contract's kind.
        failure: ProviderSignInFailure,
    },
    /// The connection to the throwaway service closed before the login ended.
    #[error("the Codex service running the MCP sign-in closed: {reason}")]
    ConnectionClosed {
        /// How it closed, in words.
        reason: String,
    },
    /// The saved sign-ins file could not be read, or did not read as Codex writes it.
    #[error("Codex's saved MCP sign-ins could not be read")]
    CredentialsUnreadable(#[source] Box<dyn Error + Send + Sync>),
    /// The saved sign-ins hold none for the server.
    #[error("Codex saved no sign-in for the MCP server")]
    NoSavedSignIn,
}

/// Reads server entries for one lookup, loading Codex's config once per root and plugins once.
pub(super) struct CodexServerEntryReader<'sources> {
    registry: &'sources CodexServiceRegistry,
    home_folder: &'sources Path,
    // Each root's merged config as a sign-in reads it, by the root it was read at.
    configs: HashMap<(Option<WslPlace>, PathBuf), CodexSignInConfig>,
    guest: OnceCell<Option<Arc<GuestHome>>>,
    plugins: Option<Vec<CodexPluginServer>>,
}

// What a sign-in reads of the person's merged config at one folder: the servers it declares,
// `None` where it declares none, and the global callback settings.
struct CodexSignInConfig {
    servers: super::session_table::CodexLoadedServers,
    callback_settings: CodexCallbackSettings,
}

// The members of the login's reply the sign-in reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginReply {
    authorization_url: String,
    #[serde(default)]
    login_id: Option<String>,
}

// The members of a completion notice the sign-in reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoginIdentity {
    name: String,
    thread_id: Option<String>,
    #[serde(default)]
    login_id: Option<String>,
}

#[derive(Deserialize)]
struct LoginCompleted {
    success: bool,
    #[serde(default)]
    error: Option<String>,
}

// One saved sign-in as Codex writes it in its file. It derives no `Debug`, since it holds tokens.
#[derive(Deserialize)]
struct CodexSavedSignIn {
    server_name: String,
    server_url: String,
    #[serde(default)]
    issuer: Option<String>,
    client_id: String,
    #[serde(deserialize_with = "read_secret")]
    access_token: SecretString,
    #[serde(default)]
    expires_at: Option<u64>,
    #[serde(default, deserialize_with = "read_optional_secret")]
    refresh_token: Option<SecretString>,
    #[serde(default)]
    scopes: Vec<String>,
}

/// Signs in to `request`'s server through Codex's own client on a throwaway service of
/// `registry`'s, the server's entry read from the person's config at the binding's root, else at
/// `home_folder`, or from the plugin that carries it, beside the global callback settings that
/// config sets; `request`'s environment rows are not read,
/// since Codex fills no variable in an entry's address. Fails with
/// [`DriverError::NoPersonServerEntry`] for a connector or a binding whose entry is gone or
/// declares another address, as the entry's read, the service's start or a request fails, and
/// with [`CodexSignInError`] for every other failure; the service is stopped and its folder
/// removed either way.
pub(crate) async fn sign_in_with_codex_client(
    registry: &CodexServiceRegistry,
    home_folder: &Path,
    request: ProviderSignInTakeoverRequest,
) -> Result<ProviderSignInTakeover, DriverError> {
    let name = request.binding.server_name().clone();
    let guest = registry.mcp_guest(&request.binding, None).await?;
    let mut entries = CodexServerEntryReader::new(registry, home_folder).for_session(guest.clone());
    let entry = entries
        .read(&request.binding, request.root_folder.as_deref())
        .await?
        .filter(|entry| {
            request.owner_client_id.as_deref() == owner_client_id(entry)
                && entry_url(entry).is_some_and(|url| names_server_at(url, &request.server_address))
        })
        .ok_or_else(|| {
            DriverError::from(NoPersonServerEntry {
                binding: request.binding.clone(),
            })
        })?;
    if let Some(expected) = &request.profile
        && expected != &entry_profile(guest.as_deref(), home_folder, &request.binding, &entry)?.0
    {
        return Err(NoPersonServerEntry {
            binding: request.binding,
        }
        .into());
    }
    let callback_settings = entries
        .read_callback_settings(&request.binding, request.root_folder.as_deref())
        .await?;
    let settings = compose_sign_in_settings(&name, entry, callback_settings)?;
    let held = registry
        .mcp_sign_in_service(guest.as_ref(), settings)
        .await?;
    let result = held
        .access(|service| async move {
            run_login(
                &service,
                &name,
                None,
                request.lifetime,
                request.authorization_url,
            )
            .await?;
            // Codex reports success only after it has saved the credentials.
            read_saved_sign_in(&service.home().codex_home, &name, &request.server_address).await
        })
        .await;
    held.release().await?;
    result
}

/// Reads the whole address each of `requests`' server entries declares, in the requests' order:
/// its `url` as Codex's merged config or the plugin's file gives it, the environment rows not
/// read, since Codex fills no variable there. Codex's config is read once for each root the
/// requests name and the plugins' files once. Each reading fails with
/// [`DriverError::NoPersonServerEntry`] for a connector and an entry that is gone or names no
/// `url`, and as its entry's read fails.
pub(crate) async fn read_codex_server_addresses(
    registry: &CodexServiceRegistry,
    home_folder: &Path,
    requests: Vec<McpServerAddressRead>,
) -> Vec<Result<McpServerAddressReading, DriverError>> {
    let mut entries = CodexServerEntryReader::new(registry, home_folder);
    let mut readings = Vec::with_capacity(requests.len());
    for request in requests {
        let entry = entries
            .read(&request.binding, request.root_folder.as_deref())
            .await;
        readings.push(entry.and_then(|entry| {
            entry
                .as_ref()
                .and_then(entry_url)
                .map(read_entry_address)
                .ok_or_else(|| {
                    NoPersonServerEntry {
                        binding: request.binding,
                    }
                    .into()
                })
        }));
    }
    readings
}

/// Reads the entry once at the selected installation. Only an issued client carries
/// a deferred redirect read. Refuse a missing entry or a change of registration kind.
pub(crate) async fn read_codex_sign_in_entry(
    registry: &Arc<CodexServiceRegistry>,
    home_folder: &Path,
    request: McpServerAddressRead,
    selection: McpSignInSelection,
) -> Result<McpSignInEntryReading, DriverError> {
    let guest = registry.mcp_guest(&request.binding, None).await?;
    let mut entries = CodexServerEntryReader::new(registry, home_folder).for_session(guest.clone());
    let entry = entries
        .read(&request.binding, request.root_folder.as_deref())
        .await?
        .ok_or_else(|| NoPersonServerEntry {
            binding: request.binding.clone(),
        })?;
    let Some(url) = entry_url(&entry) else {
        return Ok(McpSignInEntryReading::Changed);
    };
    if let McpSignInPurpose::Launch {
        reported_endpoint: Some(endpoint),
    } = &selection.purpose
        && McpSignInEndpoint::of(url)? != *endpoint
    {
        return Ok(McpSignInEntryReading::Changed);
    }
    let address = read_entry_address(url);
    let (profile, settings) =
        match entry_profile(guest.as_deref(), home_folder, &request.binding, &entry) {
            Ok(pair) => pair,
            Err(DriverError::NoPersonServerEntry(_)) => return Ok(McpSignInEntryReading::Changed),
            Err(error) => return Err(error),
        };
    if !selection.accepts(settings.as_ref(), &address, &profile) {
        return Ok(McpSignInEntryReading::Changed);
    }
    let client_id = owner_client_id(&entry).map(str::to_owned);
    let owner_client_secret = (selection.reads_secret()
        && matches!(address, McpServerAddressReading::Declared(_)))
    .then(|| read_owner_client_secret(&entry))
    .flatten();
    let callback = match (client_id, &address) {
        (Some(client_id), McpServerAddressReading::Declared(server))
            if matches!(selection.purpose, McpSignInPurpose::Launch { .. }) =>
        {
            let settings = entries
                .read_callback_settings(&request.binding, request.root_folder.as_deref())
                .await?;
            let name = request.binding.server_name();
            Some(reported_callback(
                Arc::clone(registry),
                guest,
                name.clone(),
                server.clone(),
                client_id,
                entry,
                settings.clone(),
            ))
        }
        _ => None,
    };
    Ok(McpSignInEntryReading::Selected(Box::new(McpSignInEntry {
        profile,
        address,
        callback,
        owner_client_secret,
    })))
}

fn entry_profile(
    guest: Option<&GuestHome>,
    home: &Path,
    binding: &McpServerBindingRef,
    entry: &Map<String, Value>,
) -> Result<
    (
        sidekicks_contracts::release_manifest::Sha256Hex,
        Option<McpServerSignInSettings>,
    ),
    DriverError,
> {
    let settings = read_codex_server_entry(&Value::Object(entry.clone()), binding)
        .filter(|server| matches!(server.config, McpServerConfigView::Http { .. }))
        .ok_or_else(|| NoPersonServerEntry {
            binding: binding.clone(),
        })?
        .sign_in_settings;
    let installed = guest.map(|guest| guest.host_path(&guest.user_home));
    let profile =
        McpSignInSelection::profile(installed.as_deref().unwrap_or(home), settings.as_ref())?;
    Ok((profile, settings))
}

impl From<CodexSignInError> for DriverError {
    /// A login that ended in time with Codex's reason, an unreadable reply, a timeout or no saved
    /// sign-in is the sign-in's failure of that kind; a service that closed before the login ended
    /// answers `provider.unavailable`; every other failure is the daemon's own.
    fn from(error: CodexSignInError) -> Self {
        match error {
            CodexSignInError::Failed { failure } => Self::SignInFailed(failure),
            CodexSignInError::LoginReplyUnreadable => {
                Self::SignInFailed(ProviderSignInFailure::ReplyUnreadable)
            }
            CodexSignInError::Unfinished => {
                Self::SignInFailed(ProviderSignInFailure::DidNotFinishInTime)
            }
            CodexSignInError::NoSavedSignIn => {
                Self::SignInFailed(ProviderSignInFailure::SignInNotSaved)
            }
            closed @ CodexSignInError::ConnectionClosed { .. } => {
                Self::from(provider_failure_refusal(
                    &DESCRIPTOR.provider_id(),
                    "The Codex service running the MCP sign-in closed before the sign-in finished",
                    RefusalCode::ProviderUnavailable,
                    None,
                    closed,
                ))
            }
            other @ (CodexSignInError::FolderUnmade(_)
            | CodexSignInError::CallerGone
            | CodexSignInError::CredentialsUnreadable(_)) => Self::Internal(Box::new(other)),
        }
    }
}

fn entry_url(entry: &Map<String, Value>) -> Option<&str> {
    entry.get(URL_MEMBER)?.as_str()
}

fn read_entry_address(url: &str) -> McpServerAddressReading {
    McpServerAddress::new(url).map_or(
        McpServerAddressReading::Unreadable,
        McpServerAddressReading::Declared,
    )
}

impl<'sources> CodexServerEntryReader<'sources> {
    /// Reads each effective config only once per lookup.
    pub(super) fn new(
        registry: &'sources CodexServiceRegistry,
        home_folder: &'sources Path,
    ) -> Self {
        Self {
            registry,
            home_folder,
            configs: HashMap::new(),
            guest: OnceCell::new(),
            plugins: None,
        }
    }

    /// Selects the session's own home for a root-free entry on a distribution.
    pub(super) fn for_session(mut self, guest: Option<Arc<GuestHome>>) -> Self {
        self.guest = OnceCell::new_with(Some(guest));
        self
    }

    async fn home_guest(&self) -> Result<Option<Arc<GuestHome>>, DriverError> {
        self.guest
            .get_or_try_init(|| self.registry.preferred_guest(None))
            .await
            .cloned()
    }

    /// Reads a plugin's file or Codex's merged settings at the root, else home. Returns `None`
    /// for an undeclared server and fails for connectors signed in by the account itself.
    pub(super) async fn read(
        &mut self,
        binding: &McpServerBindingRef,
        root_folder: Option<&Path>,
    ) -> Result<Option<Map<String, Value>>, DriverError> {
        let entry = match binding {
            McpServerBindingRef::Connector { .. } => {
                return Err(DriverError::from(NoPersonServerEntry {
                    binding: binding.clone(),
                }));
            }
            McpServerBindingRef::Plugin { .. } => {
                // Plugin sign-in identifies a binding without a project. Keep its
                // catalog on the same home as the provider's callback settings.
                if self.plugins.is_none() {
                    let guest = self.home_guest().await?;
                    let home = guest
                        .as_ref()
                        .map_or(self.home_folder, |guest| guest.user_home.as_path());
                    self.plugins = Some(
                        self.registry
                            .read_on_personal_folder(
                                guest.as_ref(),
                                PersonalFolderRead::Config,
                                |service| async move {
                                    let connection = service.connection()?;
                                    read_plugin_server_entries(
                                        &connection,
                                        &service.home().codex_home,
                                        home,
                                    )
                                    .await
                                },
                            )
                            .await?,
                    );
                }
                self.plugins
                    .iter()
                    .flatten()
                    .find(|server| server.declaration.binding == *binding)
                    .map(CodexPluginServer::compose_codex_entry)
            }
            McpServerBindingRef::Local { .. } => self
                .registry
                .private_mcp_entry(binding)
                .await?
                .map(|entry| entry.members().clone()),
            McpServerBindingRef::User { .. }
            | McpServerBindingRef::Project { .. }
            | McpServerBindingRef::Managed { .. } => self
                .read_config(binding, root_folder)
                .await?
                .servers
                .selected_entry(binding)
                .map(|entry| entry.members().clone()),
        };
        Ok(entry.map(|mut entry| {
            entry.remove(ENTRY_SWITCH_MEMBER);
            entry
        }))
    }

    // The global callback settings Codex's config read at `root_folder`, else at the home folder,
    // sets, which a plugin's server takes as every other server does.
    async fn read_callback_settings(
        &mut self,
        binding: &McpServerBindingRef,
        root_folder: Option<&Path>,
    ) -> Result<&CodexCallbackSettings, DriverError> {
        Ok(&self
            .read_config(binding, root_folder)
            .await?
            .callback_settings)
    }

    // The person's config as Codex's read at `root_folder`, else at the home folder, merges it,
    // read once per folder.
    async fn read_config(
        &mut self,
        binding: &McpServerBindingRef,
        root_folder: Option<&Path>,
    ) -> Result<&CodexSignInConfig, DriverError> {
        let (place, folder) = if let Some((root, place)) = binding_project(binding) {
            (place.cloned(), PathBuf::from(root))
        } else {
            let guest = self.home_guest().await?;
            let home = guest
                .as_ref()
                .map_or(self.home_folder, |guest| guest.user_home.as_path());
            (
                guest.as_ref().map(|guest| guest.place.clone()),
                root_folder.unwrap_or(home).to_owned(),
            )
        };
        let key = (place, folder.clone());
        if !self.configs.contains_key(&key) {
            let guest = match self.guest.get() {
                Some(guest) if guest.as_ref().map(|home| &home.place) == key.0.as_ref() => {
                    guest.clone()
                }
                _ => self.registry.mcp_guest(binding, None).await?,
            };
            let read = self
                .registry
                .read_on_personal_folder(
                    guest.as_ref(),
                    PersonalFolderRead::Config,
                    |service| async move {
                        let connection = service.connection()?;
                        read_codex_config::<Map<String, Value>>(&connection, Some(&folder), true)
                            .await
                    },
                )
                .await?;
            let config = CodexSignInConfig {
                callback_settings: CodexCallbackSettings::read(&read.config),
                servers: super::session_table::CodexLoadedServers::of_read(
                    crate::config_read::CodexConfigRead {
                        config: Value::Object(read.config),
                        origins: read.origins,
                        layers: read.layers,
                    },
                ),
            };
            self.configs.insert(key.clone(), config);
        }
        Ok(self
            .configs
            .get(&key)
            .expect("the folder's config was read just above"))
    }
}

/// The settings of a sign-in's own Codex home: sign-ins kept in a file, the person's global
/// `callback_settings`, and `entry` as the one server `name`, its `null` members dropped since
/// TOML has none. Fails when the entry holds a value TOML cannot write.
fn compose_sign_in_settings(
    name: &McpServerName,
    entry: Map<String, Value>,
    callback_settings: &CodexCallbackSettings,
) -> Result<String, CodexSignInError> {
    let entry = drop_nulls(Value::Object(entry));
    let mut servers = toml::Table::new();
    let unmade = |error| CodexSignInError::FolderUnmade(Box::new(error));
    servers.insert(
        name.as_str().to_owned(),
        toml::Value::try_from(TomlInput(&entry)).map_err(unmade)?,
    );
    let mut settings = toml::Table::new();
    let (store_setting, store_value) = CREDENTIALS_STORE_SETTING;
    settings.insert(store_setting.to_owned(), toml::Value::from(store_value));
    callback_settings.write_into(&mut settings);
    settings.insert(MCP_SERVERS_KEY.to_owned(), toml::Value::Table(servers));
    toml::to_string(&settings).map_err(unmade)
}

// `value` with every `null` member and item removed, at every depth.
fn drop_nulls(value: Value) -> Value {
    match value {
        Value::Object(members) => Value::Object(
            members
                .into_iter()
                .filter(|(_, member)| !member.is_null())
                .map(|(key, member)| (key, drop_nulls(member)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(
            items
                .into_iter()
                .filter(|item| !item.is_null())
                .map(drop_nulls)
                .collect(),
        ),
        scalar @ (Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_)) => scalar,
    }
}

// A redirect read uses the issued client and must never permit dynamic registration.
// Full logins use Codex's own strategy and await the matching completion.
enum LoginPurpose {
    ReadRedirect,
    Complete {
        thread_id: Option<String>,
        lifetime: Duration,
    },
}

// The transport excludes this method from recordings and removes private refusal details.
async fn request_login(
    connection: &CodexAppServerConnection,
    name: &McpServerName,
    purpose: LoginPurpose,
) -> Result<(Option<String>, Url), DriverError> {
    let (thread_id, client_registration, timeout_secs) = match purpose {
        LoginPurpose::ReadRedirect => (None, Some(McpServerOauthClientRegistration::Cimd), None),
        LoginPurpose::Complete {
            thread_id,
            lifetime,
        } => (
            thread_id,
            None,
            Some(i64::try_from(lifetime.as_secs()).unwrap_or(i64::MAX)),
        ),
    };
    let reply = connection
        .request(
            MCP_SERVER_OAUTH_LOGIN_METHOD,
            &McpServerOauthLoginParams {
                name: name.as_str().to_owned(),
                thread_id,
                client_registration,
                environment_id: None,
                scopes: None,
                timeout_secs,
            },
        )
        .await?;
    let reply = read_codex_object::<LoginReply>(reply.get())
        .ok_or(CodexSignInError::LoginReplyUnreadable)?;
    let browser_url = Url::parse(&reply.authorization_url)
        .map_err(|_unparsed| CodexSignInError::LoginReplyUnreadable)?;
    Ok((reply.login_id, browser_url))
}

// Starts the login to `name` on `service`, hands its authorization address out through
// `authorization_url` and waits, within `lifetime` and a margin, for Codex's notice that this
// login ended; Codex's own listener takes the browser's return. Fails as the start or the request
// fails, and with `CodexSignInError` otherwise.
async fn run_login(
    service: &Arc<CodexService>,
    name: &McpServerName,
    probe: Option<native::NativeLogin>,
    lifetime: Duration,
    authorization_url: oneshot::Sender<Url>,
) -> Result<(), DriverError> {
    let (notices, mut received) = LoginNotices::open(MCP_SERVER_OAUTH_LOGIN_COMPLETED_METHOD);
    let connection = service.open_detached_connection(notices).await?;
    let login = async {
        let thread_id = match probe {
            Some(native::NativeLogin {
                folder,
                config,
                account,
            }) => {
                let thread =
                    super::machine_probe::start_probe_thread(service, &connection, &folder, config)
                        .await?;
                super::policy::check_native_account(service, &account).await?;
                Some(thread)
            }
            None => None,
        };
        let (login_id, browser_url) = request_login(
            &connection,
            name,
            LoginPurpose::Complete {
                thread_id: thread_id.clone(),
                lifetime,
            },
        )
        .await?;
        authorization_url
            .send(browser_url)
            .map_err(|_unsent| CodexSignInError::CallerGone)?;
        let completed = tokio::time::timeout(lifetime + COMPLETION_MARGIN, async {
            while let Some(notice) = received.recv().await {
                match notice {
                    LoginNotice::Completed(params) => {
                        let Some(identity) = read_codex_object::<LoginIdentity>(params.get())
                        else {
                            continue;
                        };
                        if identity.name == name.as_str()
                            && identity.thread_id == thread_id
                            && identity.login_id == login_id
                        {
                            return read_codex_object::<LoginCompleted>(params.get())
                                .ok_or(CodexSignInError::LoginReplyUnreadable);
                        }
                    }
                    LoginNotice::Closed(reason) => {
                        return Err(CodexSignInError::ConnectionClosed { reason });
                    }
                }
            }
            Err(CodexSignInError::ConnectionClosed {
                reason: "the notices ended".to_owned(),
            })
        })
        .await
        .map_err(|_elapsed| CodexSignInError::Unfinished)??;
        if completed.success {
            Ok(())
        } else {
            Err(CodexSignInError::Failed {
                failure: read_codex_login_failure(completed.error.as_deref()),
            }
            .into())
        }
    }
    .await;
    if let Err(error) = connection.close().await {
        tracing::debug!(
            error = &error as &(dyn Error + 'static),
            "a Codex MCP sign-in's connection did not close cleanly"
        );
    }
    login
}

// Reads the sign-in Codex saved in `folder` for `name` at `address`.
async fn read_saved_sign_in(
    folder: &Path,
    name: &McpServerName,
    address: &McpServerAddress,
) -> Result<ProviderSignInTakeover, DriverError> {
    let Some(text) = tokio::fs::read_to_string(folder.join(CODEX_CREDENTIALS_FILE))
        .await
        .none_if_missing()
        .map_err(unreadable)?
    else {
        return Err(CodexSignInError::NoSavedSignIn.into());
    };
    Ok(read_codex_saved_sign_in(&text, name, address)?)
}

fn unreadable(error: io::Error) -> CodexSignInError {
    CodexSignInError::CredentialsUnreadable(Box::new(error))
}

/// The sign-in Codex's saved sign-ins file `text` holds for the server `name` at `address`,
/// matched by the saved name and address, never by the file's key, whose hash Codex may compute
/// differently between builds; the expiry Codex keeps in milliseconds since the epoch. Fails with
/// `CredentialsUnreadable` for a file Codex did not write, and `NoSavedSignIn` when none matches.
fn read_codex_saved_sign_in(
    text: &str,
    name: &McpServerName,
    address: &McpServerAddress,
) -> Result<ProviderSignInTakeover, CodexSignInError> {
    let saved: BTreeMap<String, CodexSavedSignIn> = serde_json::from_str(text)
        .map_err(|error| CodexSignInError::CredentialsUnreadable(Box::new(error)))?;
    let local_name = format!("{CODEX_LOCAL_NAME_PREFIX}{}", name.as_str());
    let sign_in = saved
        .into_values()
        .find(|sign_in| {
            (sign_in.server_name == name.as_str() || sign_in.server_name == local_name)
                && names_server_at(&sign_in.server_url, address)
        })
        .ok_or(CodexSignInError::NoSavedSignIn)?;
    Ok(ProviderSignInTakeover {
        access_token: sign_in.access_token,
        refresh_token: sign_in.refresh_token,
        expires_at: sign_in
            .expires_at
            .map(|milliseconds| UNIX_EPOCH + Duration::from_millis(milliseconds)),
        scopes: sign_in.scopes,
        token_type: BEARER_TOKEN_TYPE.to_owned(),
        client_id: sign_in.client_id,
        client_secret: None,
        issuer: sign_in.issuer,
    })
}

#[cfg(test)]
mod tests;
