//! The names and installation addresses of a plugin's apps come from Codex. Whether an app
//! is connected is a separate reading on each account.

use serde::Deserialize;
use serde_json::json;
use sidekicks_contracts::plugin::{PluginApp, PluginAppAccountLink, PluginAppListResponse};
use sidekicks_contracts::provider::account::label::account_label;
use sidekicks_contracts::provider::account::record::ProviderAuthMode;
use sidekicks_contracts::web_address::HttpsAddress;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::account::registry::RegisteredAccount;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::plugin::{plugin_failure, token};
use sidekicks_provider::wsl::GuestHome;

use super::request;
use crate::DESCRIPTOR;
use crate::app_server_protocol::APP_LIST_METHOD;
use crate::lifecycle::CodexDriver;
use crate::session::errors::{CodexError, read_codex_failure_words};
use crate::transport::connection::CodexPageCursors;

/// An app in a plugin's details.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct App {
    id: String,
    name: String,
    install_url: Option<String>,
}

/// Catalog metadata for one connected or installable app.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppConnection {
    /// The stable name used by the per-account app settings.
    pub(crate) id: String,
    /// The label the catalog gives this app.
    pub(crate) name: String,
    /// The catalog description, when supplied.
    pub(crate) description: Option<String>,
    is_accessible: bool,
    install_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Page {
    data: Vec<AppConnection>,
    next_cursor: Option<String>,
}

async fn connections(
    driver: &CodexDriver,
    terminal: Option<&GuestHome>,
    account: &RegisteredAccount,
    force: bool,
    apps: &[App],
) -> Result<Vec<AppConnection>, String> {
    if matches!(
        account.observed_auth_mode,
        Some(ProviderAuthMode::ApiKey | ProviderAuthMode::None)
    ) {
        return Err("Apps need a ChatGPT sign-in.".to_owned());
    }
    async {
        let guest = driver
            .registry
            .account_on_terminal(terminal, &account.account_id)
            .await
            .map_err(CodexError::Driver)?;
        driver
            .registry
            .read_on_account_home(&account.account_id, guest.as_ref(), |service| async move {
                let connection = service.connection()?;
                let selected = apps.iter().map(|app| app.id.as_str()).collect();
                app_catalog(&connection, force, &selected).await
            })
            .await
    }
    .await
    .map_err(|error| {
        read_codex_failure_words(&error).map_or_else(
            || "Couldn't check this account's apps.".to_owned(),
            sidekicks_contracts::wire::text::FreeFormText::into_string,
        )
    })
}

/// Reads only the selected plugin's apps, taking one account service at a time.
pub(super) async fn list(
    driver: &CodexDriver,
    terminal: Option<&GuestHome>,
    apps: Vec<App>,
    accounts: Vec<RegisteredAccount>,
    force: bool,
) -> Result<PluginAppListResponse, DriverError> {
    let mut rows = apps
        .iter()
        .map(|app| {
            Ok(PluginApp {
                app_id: token(&app.id)?,
                name: NonEmptyText::new(app.name.clone())
                    .ok_or_else(|| plugin_failure("Codex returned an app with no name."))?,
                accounts: Vec::new(),
            })
        })
        .collect::<Result<Vec<_>, DriverError>>()?;
    if rows.is_empty() {
        return Ok(PluginAppListResponse { apps: rows });
    }
    let plan_words = DESCRIPTOR.plan_words();
    for account in accounts {
        let name = account_label(
            &account.to_provider_account().label_fields(),
            DESCRIPTOR.name,
            &plan_words,
        )
        .and_then(NonEmptyText::new)
        .unwrap_or_else(|| {
            NonEmptyText::new(DESCRIPTOR.name.to_owned()).expect("a provider name is nonempty")
        });
        let linked_apps = connections(driver, terminal, &account, force, &apps).await;
        for (app, row) in apps.iter().zip(&mut rows) {
            let entry = linked_apps
                .as_ref()
                .ok()
                .and_then(|entries| entries.iter().find(|entry| entry.id == app.id));
            let linked = entry.is_some_and(|entry| entry.is_accessible);
            let connect_url = if linked || linked_apps.is_err() {
                None
            } else {
                entry
                    .and_then(|entry| entry.install_url.as_deref())
                    .and_then(HttpsAddress::new)
                    .or_else(|| app.install_url.as_deref().and_then(HttpsAddress::new))
            };
            let unavailable =
                if linked || connect_url.is_some() {
                    None
                } else {
                    NonEmptyText::new(
                        linked_apps.as_ref().err().cloned().unwrap_or_else(|| {
                            "Codex didn't provide a connection link.".to_owned()
                        }),
                    )
                };
            row.accounts.push(PluginAppAccountLink {
                provider_account_id: account.account_id.clone(),
                name: name.clone(),
                linked,
                connect_url,
                unavailable,
            });
        }
    }
    Ok(PluginAppListResponse { apps: rows })
}

/// Reads the selected apps from the paged catalog without fetching unrelated pages.
pub(crate) async fn app_catalog(
    connection: &crate::transport::connection::CodexAppServerConnection,
    force: bool,
    selected: &std::collections::HashSet<&str>,
) -> Result<Vec<AppConnection>, crate::session::errors::CodexError> {
    let mut result = Vec::new();
    let mut cursor = None::<String>;
    let mut cursors = CodexPageCursors::default();
    loop {
        let page: Page = request(
            connection,
            APP_LIST_METHOD,
            json!({
                "cursor":cursor,"forceRefetch":force && cursor.is_none()
            }),
        )
        .await?;
        result.extend(
            page.data
                .into_iter()
                .filter(|entry| selected.contains(entry.id.as_str())),
        );
        cursor = cursors.next(APP_LIST_METHOD, page.next_cursor)?;
        if cursor.is_none() || result.len() == selected.len() {
            return Ok(result);
        }
    }
}
