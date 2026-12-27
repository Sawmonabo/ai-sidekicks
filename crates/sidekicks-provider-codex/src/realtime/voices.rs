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
use crate::compaction::bound::project_may_override;
use crate::config_read::{CodexConfigRead, read_codex_config};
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

const MODEL: &str = "experimental_realtime_ws_model";

/// V3 uses the accepted thread configuration when the caller supplies no model.
/// A project layer that may become active on start makes the earlier read inconclusive.
pub(crate) fn thread_call_model(read: &CodexConfigRead<Value>) -> Option<String> {
    if project_may_override(read.layers.as_deref(), &[MODEL]) {
        return None;
    }
    v3_model(&read.config)
}

fn v3_model(config: &Value) -> Option<String> {
    let config = config.as_object()?;
    match config.get(MODEL) {
        None => Some("gpt-live-1.1-codex".to_owned()),
        Some(value) => Some(NonEmptyText::deserialize(value).ok()?.into_string()),
    }
}

/// Recheck only the effective folder setting. A new setting alone cannot establish
/// which configuration the live conversation accepted.
pub(super) async fn call_model(
    connection: &CodexAppServerConnection,
    folder: &Path,
) -> Option<String> {
    let config = tokio::time::timeout(
        CODEX_ACCOUNT_READ_TIMEOUT,
        read_codex_config::<Value>(connection, Some(folder), false),
    )
    .await
    .ok()?
    .ok()?;
    v3_model(&config.config)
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
