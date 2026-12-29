//! Codex alone evaluates machine, project and account requirements. Keep its refusal text whole.
//! An address or argument may carry credentials, so only daemon route URLs go on a command line.

use std::path::Path;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{LeftoverSweep, create_private_folder, replace_file_atomically};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::mcp_server::read::{McpNativeSignInState, McpServerToolDefaults};
use sidekicks_provider::driver::mcp_server::write::provider_words_without_values;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::config::server_entry::{
    ARGS_MEMBER, BEARER_TOKEN_ENV_VAR_MEMBER, COMMAND_MEMBER, CWD_MEMBER, CodexServerTransport,
    DISABLED_TOOLS_MEMBER, ENABLED_TOOLS_MEMBER, ENV_HTTP_HEADERS_MEMBER, ENV_MEMBER,
    ENV_VARS_MEMBER, HTTP_HEADERS_HELPER_MEMBER, HTTP_HEADERS_MEMBER, URL_MEMBER,
    read_codex_server_transport,
};
use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::lifecycle::naming::lockdown::write_exec_overrides;
use crate::rules::CODEX_PROJECT_SETTINGS_FOLDER;
use crate::service::command::{CommandHome, resolve_command_home, run_codex_command};
use crate::service::registry::home_exec_switches;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::session::errors::CodexError;
use crate::thread::settings::MCP_SERVERS_KEY;
use crate::toml_input::TomlInput;

mod observations;

pub(crate) use observations::CodexMcpObservations;
pub(super) use observations::ObservationSource;

const LIST: &[&str] = &["list", "--json"];

/// One transient policy read. Transports may include private values for an exact comparison.
/// Never log or cache this record.
#[derive(Deserialize)]
pub(super) struct ListedServer {
    /// The exact name Codex used for its decision.
    pub(super) name: String,
    /// Whether Codex would start this declaration here.
    pub(super) enabled: bool,
    disabled_reason: Option<String>,
    /// Codex's account-local credential state.
    auth_status: Option<String>,
    transport: Option<Transport>,
    // Only `mcp get` reports tool filters. Preserve a missing report separately
    // from a reported null (unrestricted) or an empty allowlist (none allowed).
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    enabled_tools: Option<Value>,
    #[serde(default, deserialize_with = "sidekicks_contracts::wire::present")]
    disabled_tools: Option<Value>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Transport {
    Stdio {
        command: String,
        args: Vec<String>,
        env: Value,
        env_vars: Vec<Value>,
        cwd: Value,
    },
    StreamableHttp {
        url: String,
        bearer_token_env_var: Value,
        http_headers: Value,
        env_http_headers: Value,
        http_headers_helper: Value,
    },
}

impl ListedServer {
    /// Logout removes stored OAuth grants. A configured header or environment variable stays.
    pub(super) fn sign_in_state(&self) -> McpNativeSignInState {
        match self.auth_status.as_deref() {
            Some("o_auth") => McpNativeSignInState::Revocable,
            Some("bearer_token") => McpNativeSignInState::Configured,
            _ => McpNativeSignInState::SignedOut,
        }
    }

    /// The verified selection may narrow Codex's effective filters to preserve
    /// personal limits. A missing or unreadable list never establishes permission.
    pub(super) fn matches_filters(&self, selected: &McpServerToolDefaults) -> bool {
        let (Some(enabled), Some(disabled)) = (&self.enabled_tools, &self.disabled_tools) else {
            return false;
        };
        let members = Map::from_iter([
            (ENABLED_TOOLS_MEMBER.to_owned(), enabled.clone()),
            (DISABLED_TOOLS_MEMBER.to_owned(), disabled.clone()),
        ]);
        super::config::tools::tool_limits(&members, None)
            .is_some_and(|reported| reported.permits_tools(selected))
    }

    /// A switch by itself has no requirement source. Keep the full provider wording.
    pub(super) fn requirement(&self) -> Option<&str> {
        self.disabled_reason
            .as_deref()
            .filter(|reason| !self.enabled && reason.starts_with("requirements ("))
    }

    /// Match the complete identity printed by Codex before using any decision or sign-in.
    pub(super) fn at(&self, transport: &CodexServerTransport) -> bool {
        match (self.transport.as_ref(), transport) {
            (Some(Transport::StreamableHttp { url, .. }), CodexServerTransport::Url(address)) => {
                url == address
            }
            (
                Some(Transport::Stdio { command, args, .. }),
                CodexServerTransport::Command {
                    command: executable,
                    args: arguments,
                },
            ) => command == executable && args == arguments,
            _ => false,
        }
    }

    /// Read one selected name. `mcp get` returns its configured transport without running
    /// an auth discovery pass on every HTTP server. Fails if the provider cannot report it.
    pub(super) async fn get(
        service: &CodexService,
        folder: &Path,
        name: &McpServerName,
    ) -> Result<Self, CodexError> {
        let args = ["get", "--json", "--", name.as_str()];
        let output = run(service, Some(folder), Vec::new(), &args, None).await?;
        parse(&output)
    }

    /// A wrapped program or probe needs the exact transport selected by Codex on this
    /// account and in this project. Codex redacts header helper commands, so those
    /// declarations must remain native.
    pub(super) fn permits(&self, name: &str, entry: &Map<String, Value>) -> bool {
        if !self.enabled || self.name != name {
            return false;
        }
        let Some(transport) = read_codex_server_transport(&Value::Object(entry.clone())) else {
            return false;
        };
        if !self.at(&transport) {
            return false;
        }
        let field = |key: &str| entry.get(key).unwrap_or(&Value::Null);
        match &self.transport {
            Some(Transport::Stdio {
                env, env_vars, cwd, ..
            }) => {
                field(ENV_MEMBER) == env
                    && field(CWD_MEMBER) == cwd
                    && field(ENV_VARS_MEMBER)
                        .as_array()
                        .map_or(&[][..], Vec::as_slice)
                        == env_vars.as_slice()
            }
            Some(Transport::StreamableHttp {
                bearer_token_env_var,
                http_headers,
                env_http_headers,
                http_headers_helper,
                ..
            }) => {
                field(BEARER_TOKEN_ENV_VAR_MEMBER) == bearer_token_env_var
                    && field(HTTP_HEADERS_MEMBER) == http_headers
                    && field(ENV_HTTP_HEADERS_MEMBER) == env_http_headers
                    && field(HTTP_HEADERS_HELPER_MEMBER).is_null()
                    && http_headers_helper.is_null()
            }
            None => false,
        }
    }
}

/// A list of Codex's own names used to disable tools in a one-shot command.
/// Fails if the command cannot run or does not return a server list.
pub(crate) async fn list_mcp_server_names(
    dependencies: &CodexServiceDependencies,
    executable: &ResolvedProviderExecutable,
    home: &CommandHome,
    deadline: Instant,
    cancel: Option<&CancellationToken>,
) -> Result<Vec<String>, CodexError> {
    let output = Command {
        dependencies,
        executable,
        home,
        deadline,
        cancel,
    }
    .run(None, Vec::new(), LIST)
    .await?;
    Ok(parse::<Vec<ListedServer>>(&output)?
        .into_iter()
        .map(|server| server.name)
        .collect())
}

struct Command<'command> {
    dependencies: &'command CodexServiceDependencies,
    executable: &'command ResolvedProviderExecutable,
    home: &'command CommandHome,
    deadline: Instant,
    cancel: Option<&'command CancellationToken>,
}

impl Command<'_> {
    async fn run(
        &self,
        folder: Option<&Path>,
        overrides: Vec<(String, Value)>,
        arguments: &[&str],
    ) -> Result<String, CodexError> {
        let mut switches = home_exec_switches(&self.home.target.kind);
        switches.extend(write_exec_overrides(overrides)?);
        switches.push("mcp".to_owned());
        switches.extend(arguments.iter().map(|argument| (*argument).to_owned()));
        let mut launch =
            compose_codex_native_launch(&self.dependencies.data_folder, self.executable, switches)
                .await?
                .launch;
        launch.check = self.home.check.clone();
        launch.cancel = self.cancel.cloned();
        if let Some(folder) = folder {
            launch.working_folder = folder.to_path_buf();
        }
        let result = run_codex_command(&self.dependencies.spawner, launch, self.deadline, None)
            .await
            .map_err(|error| CodexError::Transport {
                detail: provider_words_without_values(&error.to_string()),
                cause: None,
            });
        self.home.verify().await.map_err(CodexError::Driver)?;
        result
    }
}

fn parse<T: serde::de::DeserializeOwned>(output: &str) -> Result<T, CodexError> {
    // Deserializer errors may quote values from the provider's unredacted output.
    serde_json::from_str(output).map_err(|error| CodexError::Transport {
        detail: format!(
            "Codex's MCP server list could not be read at line {}, column {}.",
            error.line(),
            error.column()
        ),
        cause: None,
    })
}

async fn run(
    service: &CodexService,
    folder: Option<&Path>,
    overrides: Vec<(String, Value)>,
    arguments: &[&str],
    logout_account: Option<&ProviderAccountId>,
) -> Result<String, CodexError> {
    let dependencies = service.dependencies();
    // Configuration belongs to the exact home that runs the conversation. Only logout
    // needs the persisted credentials of an account held in memory on another home.
    let home = if let Some(account) = logout_account {
        resolve_command_home(service, Some(account)).await?
    } else {
        CommandHome::for_service(service)?
    };
    let executable = home
        .executable(dependencies, dependencies.guest.as_ref())
        .await
        .map_err(CodexError::Driver)?;
    if let Some(account) = logout_account {
        super::policy::check_native_account(service, account).await?;
    }
    Command {
        dependencies,
        executable: &executable,
        home: &home,
        deadline: Instant::now() + dependencies.startup_timeout,
        cancel: None,
    }
    .run(folder, overrides, arguments)
    .await
}

/// The provider's own answers for one home. The random name checks whether Codex would
/// refuse a new proxy alias. The entry has no arguments or credentials and is never started.
pub(super) struct Listing {
    /// The configured servers Codex listed.
    pub(super) servers: Vec<ListedServer>,
    /// Codex's reason for refusing a new proxy name.
    pub(super) refusal: Option<String>,
}

impl Listing {
    // An exact-name allowlist places all new aliases under Codex's own control.
    // Use the same fresh name and command for startup and live checks.
    fn route_probe() -> (String, Value) {
        let name = format!("sidekicks_{}", mint_uuid_v7().simple());
        let entry = json!({COMMAND_MEMBER:name});
        (name, entry)
    }

    /// Whether this home can still front an external server here. Get one unused
    /// name without running authentication discovery or passing private arguments.
    pub(super) async fn permits_routes(
        service: &CodexService,
        folder: &Path,
    ) -> Result<bool, CodexError> {
        let (name, entry) = Self::route_probe();
        let args = ["get", "--json", "--", name.as_str()];
        let config = vec![(MCP_SERVERS_KEY.to_owned(), json!({(name.as_str()):entry}))];
        let answer = run(service, Some(folder), config, &args, None).await?;
        let listed: ListedServer = parse(&answer)?;
        let transport = read_codex_server_transport(&entry).expect("probe names a command");
        if listed.name != name || !listed.at(&transport) {
            return Err(unreported_identity());
        }
        Ok(listed.enabled)
    }

    /// Reads the real declarations plus any service-owned routes, never their headers.
    pub(super) async fn read(
        service: &CodexService,
        folder: Option<&Path>,
        mut routes: Map<String, Value>,
    ) -> Result<Self, CodexError> {
        let (probe, entry) = Self::route_probe();
        routes.insert(probe.clone(), entry);
        let requested: Vec<_> = routes
            .iter()
            .map(|(name, entry)| {
                (
                    name.clone(),
                    read_codex_server_transport(entry)
                        .expect("every route has an address or command"),
                )
            })
            .collect();
        let output = run(
            service,
            folder,
            vec![(MCP_SERVERS_KEY.to_owned(), Value::Object(routes))],
            LIST,
            None,
        )
        .await?;
        let servers: Vec<ListedServer> = parse(&output)?;
        let mut list = Self {
            servers,
            refusal: None,
        };
        for (name, transport) in requested {
            let server = list
                .server(&name, &transport)
                .ok_or_else(unreported_identity)?;
            if name == probe {
                if !server.enabled && server.requirement().is_none() {
                    return Err(unreported_identity());
                }
                list.refusal = server.requirement().map(str::to_owned);
            }
        }
        Ok(list)
    }

    /// The answer for this declaration if it is configured on this home.
    pub(super) fn server(
        &self,
        name: &str,
        transport: &CodexServerTransport,
    ) -> Option<&ListedServer> {
        self.servers
            .iter()
            .find(|server| server.name == name && server.at(transport))
    }
}

/// A missing result cannot establish that the provider would permit this declaration.
pub(super) fn unreported_identity() -> CodexError {
    CodexError::Transport {
        detail: "Codex did not report the requested tool server identity.".to_owned(),
        cause: None,
    }
}

/// Runs logout against the account's own declaration. When it came from the session
/// instead, send the same identity through a private project layer.
pub(super) async fn logout(
    service: &CodexService,
    account: &ProviderAccountId,
    folder: &Path,
    name: &McpServerName,
    transport: &CodexServerTransport,
) -> Result<(), CodexError> {
    let list = Listing::read(service, Some(folder), Map::new()).await?;
    if let Some(server) = list.server(name.as_str(), transport) {
        if server.sign_in_state() != McpNativeSignInState::Revocable {
            return Err(unreported_identity());
        }
        run(
            service,
            Some(folder),
            Vec::new(),
            &["logout", "--", name.as_str()],
            Some(account),
        )
        .await?;
    } else if list
        .servers
        .iter()
        .any(|server| server.name == name.as_str())
    {
        // A project overlay could inherit the other server's credential name or enterprise
        // authentication mode and remove its credentials.
        return Err(unreported_identity());
    } else {
        supplemental(
            service,
            Map::from_iter([(name.as_str().to_owned(), identity(transport))]),
            Some((name, transport, account)),
        )
        .await?;
    }
    Ok(())
}

/// Only the identity fields Codex compares. No environment, headers or OAuth client data.
pub(super) fn identity(transport: &CodexServerTransport) -> Value {
    match transport {
        CodexServerTransport::Url(url) => json!({URL_MEMBER:url}),
        CodexServerTransport::Command { command, args } => {
            json!({COMMAND_MEMBER:command,ARGS_MEMBER:args})
        }
    }
}

/// Run the account's CLI with extra identities in a private project layer. The folder
/// lives only for the command, including when its caller cancels the request.
pub(super) async fn supplemental(
    service: &CodexService,
    identities: Map<String, Value>,
    logout: Option<(&McpServerName, &CodexServerTransport, &ProviderAccountId)>,
) -> Result<Vec<ListedServer>, CodexError> {
    let dependencies = service.dependencies();
    let guest = dependencies.guest.as_deref();
    let scratch = ReadFolder::create(
        &dependencies.data_folder,
        guest.map(|home| (home, &dependencies.spawner)),
        &["codex", "mcp"],
    )
    .await
    .map_err(CodexError::Driver)?;
    let folder = scratch.path().to_owned();
    let directory = guest
        .map_or_else(|| folder.clone(), |guest| guest.host_path(&folder))
        .join(CODEX_PROJECT_SETTINGS_FOLDER);
    let content =
        toml::to_string(&TomlInput(&json!({MCP_SERVERS_KEY:identities}))).map_err(|error| {
            CodexError::Transport {
                detail: "Codex's server identities could not be prepared.".to_owned(),
                cause: Some(Box::new(error)),
            }
        })?;
    let failure = |error: Box<dyn std::error::Error + Send + Sync>| CodexError::Transport {
        detail: "A private Codex settings folder could not be prepared.".to_owned(),
        cause: Some(error),
    };
    // Keep ownership on the writing task so cancellation cannot race a late file creation.
    let scratch = tokio::task::spawn_blocking(
        move || -> Result<ReadFolder, Box<dyn std::error::Error + Send + Sync>> {
            create_private_folder(&directory)?;
            replace_file_atomically(
                &directory.join(CODEX_CONFIG_FILE_NAME),
                content.as_bytes(),
                0o600,
                LeftoverSweep::Unswept,
            )?;
            Ok(scratch)
        },
    )
    .await
    .map_err(|error| failure(Box::new(error)))?
    .map_err(failure)?;
    let settings = vec![
        (
            "project_root_markers".to_owned(),
            json!([CODEX_PROJECT_SETTINGS_FOLDER]),
        ),
        (
            "projects".to_owned(),
            json!({(folder.to_string_lossy()):{"trust_level":"trusted"}}),
        ),
    ];
    let output = run(service, Some(&folder), settings.clone(), LIST, None).await?;
    let servers: Vec<ListedServer> = parse(&output)?;
    if let Some((name, transport, account)) = logout {
        if !servers.iter().any(|server| {
            server.name == name.as_str()
                && server.at(transport)
                && server.sign_in_state() == McpNativeSignInState::Revocable
        }) {
            return Err(unreported_identity());
        }
        run(
            service,
            Some(&folder),
            settings,
            &["logout", "--", name.as_str()],
            Some(account),
        )
        .await?;
    }
    scratch.remove().await;
    Ok(servers)
}
