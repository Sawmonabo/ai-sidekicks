//! An account can report its next speaking voice. A call uses its own thread's model.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::driver::read_current_account;
use sidekicks_provider::record_readers::{read_non_empty_string, read_non_empty_text};

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    ACCOUNT_VOICE_SETTINGS_READ_METHOD, AccountVoiceSettingsReadParams,
};
use crate::auth_status::CODEX_ACCOUNT_READ_TIMEOUT;
use crate::config_read::read_codex_config;
use crate::lifecycle::CodexDriver;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object};

#[derive(Deserialize)]
struct Reply {
    selected: NonEmptyText,
    voices: Vec<Value>,
}

/// Use an existing shared connection, or an existing pinned one on the same account.
/// Looking at settings must never prepare a home, start a server or write a selection.
pub(super) async fn selected_name(
    driver: &CodexDriver,
    account: &ProviderAccountId,
) -> Option<NonEmptyText> {
    let accounts = &driver.parts().ok()?.ports.provider_accounts;
    let current = || read_current_account(accounts, DESCRIPTOR.provider_id());
    if current().await.ok()? != *account {
        return None;
    }
    let service = driver.registry.live_account_service(account).await.ok()??;
    let connection = service.connection().ok()?;
    // Keep the same login through the final account and service checks.
    let _read = service.hold_payer(account, &connection).ok()?;
    if service.is_coming_back() || service.dependencies().switching.held_login().is_some() {
        return None;
    }
    let reply = connection
        .request_within(
            ACCOUNT_VOICE_SETTINGS_READ_METHOD,
            &AccountVoiceSettingsReadParams {
                spoken_language: None,
            },
            CODEX_ACCOUNT_READ_TIMEOUT,
        )
        .await
        .ok()?;
    let registered = driver.registry.live_account_service(account).await.ok()??;
    if current().await.ok()? != *account
        || !Arc::ptr_eq(&service, &registered)
        || !service.serves_account_on(account, &connection)
        || service.is_coming_back()
        || service.dependencies().switching.held_login().is_some()
    {
        return None;
    }
    let Reply { selected, voices } = read_codex_object(reply.get())?;
    let voice = voices
        .iter()
        .filter_map(Value::as_object)
        .find(|row| read_non_empty_string(row, "voice") == Some(selected.as_str()))?;
    read_non_empty_text(voice, "name").filter(|name| !name.as_str().trim().is_empty())
}

#[derive(Deserialize)]
struct CallConfig {
    experimental_realtime_ws_model: Option<NonEmptyText>,
}

/// The V3 start response does not report a model. Only a successful read with no override
/// implies Codex's V3 default. An unreadable configuration leaves the duration unpriced.
pub(super) async fn call_model(
    connection: &CodexAppServerConnection,
    folder: &Path,
) -> Option<String> {
    let config = tokio::time::timeout(
        CODEX_ACCOUNT_READ_TIMEOUT,
        read_codex_config::<CallConfig>(connection, Some(folder), false),
    )
    .await
    .ok()?
    .ok()?;
    Some(config.config.experimental_realtime_ws_model.map_or_else(
        || "gpt-live-1.1-codex".to_owned(),
        NonEmptyText::into_string,
    ))
}

/// Published duration prices, in micro-dollars per minute. Token-priced models have no
/// duration price. The held price list's exact model row takes precedence at call end.
pub(super) fn minute_rate(model: &str) -> Option<u64> {
    match model {
        "gpt-live-1" | "gpt-live-1.1" => Some(50_000),
        "gpt-realtime-translate" => Some(34_000),
        "gpt-realtime-whisper" | "gpt-live-transcribe" => Some(17_000),
        _ => None,
    }
}
