//! Codex alone evaluates machine, project and account requirements. Keep its refusal text whole.
//! An address or argument may carry credentials, so only daemon route URLs go on a command line.

use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Map, Value, json};
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_platforms::{LeftoverSweep, create_private_folder, replace_file_atomically};
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::driver::mcp_server::write::provider_words_without_values;
use sidekicks_provider::spawned_version::ResolvedProviderExecutable;

use super::config::server_entry::{ARGS_MEMBER, COMMAND_MEMBER, CodexServerTransport, URL_MEMBER};
use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::lifecycle::naming::lockdown::write_exec_overrides;
use crate::rules::CODEX_PROJECT_SETTINGS_FOLDER;
use crate::service::command::{resolve_command_home, run_codex_command};
use crate::service::home::CodexHomeKind;
use crate::service::registry::home_exec_switches;
use crate::service::supervisor::start::compose_codex_native_launch;
use crate::service::supervisor::{CodexService, CodexServiceDependencies};
use crate::session::errors::CodexError;
use crate::thread::settings::MCP_SERVERS_KEY;

const LIST: &[&str] = &["list", "--json"];

/// The provider's policy and sign-in answers for one server. No headers or environment
/// values are retained.
#[derive(Deserialize)]
pub(super) struct ListedServer {
    /// The exact name Codex used for its decision.
    pub(super) name: String,
    /// Whether Codex would start this declaration here.
    pub(super) enabled: bool,
    disabled_reason: Option<String>,
    /// Codex's account-local credential state.
    pub(super) auth_status: Option<String>,
    #[serde(default)]
    transport: Transport,
}

#[derive(Deserialize, Default)]
struct Transport {
    url: Option<String>,
}

impl ListedServer {
    /// A switch by itself has no requirement source. Keep the full provider wording.
    pub(super) fn requirement(&self) -> Option<&str> {
        self.disabled_reason
            .as_deref()
            .filter(|reason| !self.enabled && reason.starts_with("requirements ("))
    }

    /// A different account can declare the same name for an unrelated address.
    pub(super) fn at(&self, transport: &CodexServerTransport) -> bool {
        match transport {
            CodexServerTransport::Url(address) => self.transport.url.as_ref() == Some(address),
            CodexServerTransport::Command { .. } => self.transport.url.is_none(),
        }
    }
}

/// A list of Codex's own names used to disable tools in a one-shot command.
/// Fails if the command cannot run or does not return a server list.
pub(crate) async fn list_mcp_server_names(
    dependencies: &CodexServiceDependencies,
    executable: &ResolvedProviderExecutable,
    home_kind: &CodexHomeKind,
    deadline: Duration,
) -> Result<Vec<String>, CodexError> {
    let output = Command {
        dependencies,
        executable,
        home_kind,
        deadline,
    }
    .run(None, Vec::new(), LIST)
    .await?;
    Ok(parse(&output)?
        .into_iter()
        .map(|server| server.name)
        .collect())
}

struct Command<'command> {
    dependencies: &'command CodexServiceDependencies,
    executable: &'command ResolvedProviderExecutable,
    home_kind: &'command CodexHomeKind,
    deadline: Duration,
}

impl Command<'_> {
    async fn run(
        &self,
        folder: Option<&Path>,
        overrides: Vec<(String, Value)>,
        arguments: &[&str],
    ) -> Result<String, CodexError> {
        let mut switches = home_exec_switches(self.home_kind);
        switches.extend(write_exec_overrides(overrides));
        switches.push("mcp".to_owned());
        switches.extend(arguments.iter().map(|argument| (*argument).to_owned()));
        let mut launch =
            compose_codex_native_launch(&self.dependencies.data_folder, self.executable, switches)
                .await?
                .launch;
        if let Some(folder) = folder {
            launch.working_folder = folder.to_path_buf();
        }
        run_codex_command(&self.dependencies.spawner, launch, self.deadline, None)
            .await
            .map_err(|error| CodexError::Transport {
                detail: provider_words_without_values(&error.to_string()),
                cause: None,
            })
    }
}

fn parse(output: &str) -> Result<Vec<ListedServer>, CodexError> {
    serde_json::from_str(output).map_err(|error| CodexError::Transport {
        detail: "Codex's MCP server list could not be read.".to_owned(),
        cause: Some(Box::new(error)),
    })
}

async fn run(
    service: &CodexService,
    folder: Option<&Path>,
    overrides: Vec<(String, Value)>,
    arguments: &[&str],
) -> Result<String, CodexError> {
    let dependencies = service.dependencies();
    let home = resolve_command_home(service, service.provider_account_id().as_ref()).await?;
    let executable = dependencies
        .program
        .resolve(&home)
        .await
        .map_err(CodexError::Driver)?;
    Command {
        dependencies,
        executable: &executable,
        home_kind: &home.kind,
        deadline: dependencies.startup_timeout,
    }
    .run(folder, overrides, arguments)
    .await
}

/// The provider's own answers for one home. The random name checks whether Codex would
/// refuse a new proxy alias. The entry has no arguments or credentials and is never started.
pub(super) struct Listing {
    /// The configured servers Codex listed.
    pub(super) servers: Vec<ListedServer>,
    /// Whether a new identity is subject to an allowlist.
    pub(super) requires_identity: bool,
    /// The temporary name Codex evaluated.
    pub(super) probe: String,
}

impl Listing {
    /// Reads the real declarations plus any service-owned routes, never their headers.
    pub(super) async fn read(
        service: &CodexService,
        folder: Option<&Path>,
        mut routes: Map<String, Value>,
    ) -> Result<Self, CodexError> {
        let probe = format!("sidekicks_{}", mint_uuid_v7().simple());
        routes.insert(probe.clone(), json!({COMMAND_MEMBER:probe}));
        let output = run(
            service,
            folder,
            vec![(MCP_SERVERS_KEY.to_owned(), Value::Object(routes))],
            LIST,
        )
        .await?;
        let servers = parse(&output)?;
        let requires_identity = servers
            .iter()
            .find(|server| server.name == probe)
            .is_some_and(|server| server.requirement().is_some());
        Ok(Self {
            servers,
            requires_identity,
            probe,
        })
    }

    /// The answer for this server if it is configured on this home.
    pub(super) fn named(&self, name: &str) -> Option<&ListedServer> {
        self.servers.iter().find(|server| server.name == name)
    }
}

/// Runs logout against the account's own declaration. When it came from the session
/// instead, send the same identity through a private project layer.
pub(super) async fn logout(
    service: &CodexService,
    folder: &Path,
    name: &McpServerName,
    transport: &CodexServerTransport,
) -> Result<(), CodexError> {
    let list = Listing::read(service, Some(folder), Map::new()).await?;
    if list
        .named(name.as_str())
        .is_some_and(|server| server.at(transport))
    {
        run(
            service,
            Some(folder),
            Vec::new(),
            &["logout", "--", name.as_str()],
        )
        .await?;
    } else {
        supplemental(
            service,
            Map::from_iter([(name.as_str().to_owned(), identity(transport))]),
            Some(name),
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
    logout: Option<&McpServerName>,
) -> Result<Vec<ListedServer>, CodexError> {
    let dependencies = service.dependencies();
    let guest = dependencies.guest.as_deref();
    let scratch = ReadFolder::create(&dependencies.data_folder, guest, &["codex", "mcp"])
        .await
        .map_err(CodexError::Driver)?;
    let folder = scratch.path().to_owned();
    let directory = guest
        .map_or_else(|| folder.clone(), |guest| guest.host_path(&folder))
        .join(CODEX_PROJECT_SETTINGS_FOLDER);
    let content = toml::to_string(&json!({MCP_SERVERS_KEY:identities})).map_err(|error| {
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
    let output = run(service, Some(&folder), settings.clone(), LIST).await?;
    let servers = parse(&output)?;
    if let Some(name) = logout {
        let expected = identities[name.as_str()][URL_MEMBER].as_str();
        if expected.is_none()
            || !servers.iter().any(|server| {
                server.name == name.as_str() && server.transport.url.as_deref() == expected
            })
        {
            return Err(CodexError::Transport {
                detail: "Codex did not report the selected server for sign-out.".to_owned(),
                cause: None,
            });
        }
        run(
            service,
            Some(&folder),
            settings,
            &["logout", "--", name.as_str()],
        )
        .await?;
    }
    scratch.remove().await;
    Ok(servers)
}
