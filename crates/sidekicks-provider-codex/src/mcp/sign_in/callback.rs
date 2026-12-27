//! Ask Codex for the redirect of an already registered client. The private
//! service closes before the daemon binds the same port. Its authorization
//! request never reaches the browser.

use std::sync::Arc;

use serde_json::{Map, Value};
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::mcp::server::config::McpServerAddress;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::sign_in::{McpSignInCallback, RedirectAddress};
use sidekicks_provider::driver::mcp_server::address::names_server_at;
use sidekicks_provider::wsl::GuestHome;
use url::Url;

use super::{CodexSignInError, LoginPurpose, compose_sign_in_settings, request_login};
use crate::config_read::read_codex_config;
use crate::mcp::config::server_entry::{URL_MEMBER, owner_client_id};
use crate::mcp::session_table::CodexLoadedServers;
use crate::service::registry::CodexServiceRegistry;

/// The setting naming the fixed port Codex's sign-in listener binds where a server names none.
const CALLBACK_PORT_SETTING: &str = "mcp_oauth_callback_port";

/// The setting naming the redirect Codex sends in place of its listener's address.
const CALLBACK_URL_SETTING: &str = "mcp_oauth_callback_url";

/// Codex's global callback settings, as its merged config at the sign-in's folder sets them.
#[derive(Clone)]
pub(super) struct CodexCallbackSettings {
    port: Option<u16>,
    url: Option<String>,
}

impl CodexCallbackSettings {
    /// The settings `config`, a merged config Codex's config read answers, sets; a value of
    /// another type reads as unset.
    pub(super) fn read(config: &Map<String, Value>) -> Self {
        Self {
            port: config
                .get(CALLBACK_PORT_SETTING)
                .and_then(Value::as_u64)
                .and_then(|port| u16::try_from(port).ok()),
            url: config
                .get(CALLBACK_URL_SETTING)
                .and_then(Value::as_str)
                .map(str::to_owned),
        }
    }

    /// Writes each setting that is set into `settings`, a sign-in's own Codex home's, so Codex's
    /// own client there binds and sends what the person's Codex would.
    pub(super) fn write_into(&self, settings: &mut toml::Table) {
        if let Some(port) = self.port {
            settings.insert(
                CALLBACK_PORT_SETTING.to_owned(),
                toml::Value::Integer(i64::from(port)),
            );
        }
        if let Some(url) = &self.url {
            settings.insert(
                CALLBACK_URL_SETTING.to_owned(),
                toml::Value::String(url.clone()),
            );
        }
    }
}

// The exact entry used to read the client secret. Never expose its contents in errors.
struct OwnerLogin {
    registry: Arc<CodexServiceRegistry>,
    guest: Option<Arc<GuestHome>>,
    name: McpServerName,
    server: McpServerAddress,
    client_id: String,
    entry: Map<String, Value>,
    settings: CodexCallbackSettings,
}

/// Defer even the settings file until the daemon has selected this client.
pub(super) fn reported_callback(
    registry: Arc<CodexServiceRegistry>,
    guest: Option<Arc<GuestHome>>,
    name: McpServerName,
    server: McpServerAddress,
    client_id: String,
    entry: Map<String, Value>,
    settings: CodexCallbackSettings,
) -> McpSignInCallback {
    let login = Arc::new(OwnerLogin {
        registry,
        guest,
        name,
        server,
        client_id: client_id.clone(),
        entry,
        settings,
    });
    McpSignInCallback::Reported {
        client_id,
        read: Arc::new(move || Box::pin(Arc::clone(&login).read())),
    }
}

impl OwnerLogin {
    // Verify the effective entry before requesting a login. A missing or blank
    // client would put Codex on its registration path.
    async fn read(self: Arc<Self>) -> Result<RedirectAddress, DriverError> {
        let settings = compose_sign_in_settings(&self.name, self.entry.clone(), &self.settings)?;
        let held = self
            .registry
            .mcp_sign_in_service(self.guest.as_ref(), settings)
            .await?;
        let result = held
            .access(|service| async move {
                let connection = service.connection()?;
                let config = read_codex_config::<Value>(&connection, None, false)
                    .await?
                    .config;
                let loaded = CodexLoadedServers::of_config(config);
                if !loaded.entry(self.name.as_str()).is_some_and(|entry| {
                    let members = entry.members();
                    owner_client_id(members) == Some(self.client_id.as_str())
                        && members
                            .get(URL_MEMBER)
                            .and_then(Value::as_str)
                            .is_some_and(|url| names_server_at(url, &self.server))
                }) {
                    return Err(CodexSignInError::LoginReplyUnreadable.into());
                }
                let (_, authorization) =
                    request_login(&connection, &self.name, LoginPurpose::ReadRedirect).await?;
                redirect_for_client(&authorization, &self.client_id)
                    .ok_or_else(|| CodexSignInError::LoginReplyUnreadable.into())
            })
            .await;
        held.release().await?;
        result
    }
}

// Decode each parameter once. Keep the redirect's original spelling, including
// any explicit default port. Never take an ambiguous response or another client.
fn redirect_for_client(authorization: &Url, client_id: &str) -> Option<RedirectAddress> {
    if !matches!(authorization.scheme(), "https" | "http")
        || !authorization.username().is_empty()
        || authorization.password().is_some()
        || authorization.fragment().is_some()
    {
        return None;
    }
    let mut matched = false;
    let mut redirect = None;
    for (key, value) in authorization.query_pairs() {
        match key.as_ref() {
            "client_id" if !matched && value == client_id => matched = true,
            "redirect_uri"
                if redirect.is_none() && !value.contains(char::REPLACEMENT_CHARACTER) =>
            {
                redirect = Some(RedirectAddress::parse(&value).ok()?);
            }
            "client_id" | "redirect_uri" => return None,
            _ => {}
        }
    }
    redirect.filter(|_| matched)
}
