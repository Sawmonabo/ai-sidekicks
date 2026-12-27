//! An account can report its next speaking voice. A call uses its own thread's model.

use std::path::Path;
use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_provider::record_readers::{read_non_empty_string, read_non_empty_text};
use tokio::time::{Instant, timeout_at};

use crate::app_server_protocol::{
    ACCOUNT_VOICE_SETTINGS_READ_METHOD, AccountVoiceSettingsReadParams,
};
use crate::auth_status::CODEX_ACCOUNT_READ_TIMEOUT;
use crate::compaction::bound::project_may_override;
use crate::config_read::{CodexConfigRead, read_codex_config};
use crate::lifecycle::CodexDriver;
use crate::service::command::catalog::CatalogLogin;
use crate::service::command::changed_command_home;
use crate::transport::connection::{CodexAppServerConnection, CodexRequests, read_codex_object};

#[derive(Deserialize)]
struct Reply {
    selected: NonEmptyText,
    voices: Vec<Value>,
}

/// A session must use its live thread, even when another service shares its payer.
/// Looking at settings must never prepare a home, start a server or write a selection.
pub(super) async fn selected_name(
    driver: &CodexDriver,
    account: &ProviderAccountId,
    conversation: Option<(SessionId, String)>,
) -> Option<NonEmptyText> {
    let (service, connection, registration) = match conversation {
        Some((session, thread)) => {
            let view = driver.sessions.views.conversation(session)?;
            if view.provider_account_id != *account || view.thread_id != thread {
                return None;
            }
            (
                view.service,
                view.connection.upgrade()?,
                Some(view.registration),
            )
        }
        None => {
            let service = driver.registry.live_account_service(account).await.ok()??;
            let connection = service.connection().ok()?;
            (service, connection, None)
        }
    };
    let login = CatalogLogin::capture(&service, &connection).ok()?;
    let deadline = Instant::now() + CODEX_ACCOUNT_READ_TIMEOUT;
    // A fresh sign-in can reuse the account ID while this service still carries the old login.
    if service.uses_handed_login() {
        timeout_at(deadline, login.verified_generation(&service, account, None))
            .await
            .ok()?
            .ok()?;
    }
    // A display read must decline a changed home without requesting a restart.
    let _read = service.hold_existing_payer(account, &connection).ok()?;
    let verify = || {
        if registration
            .as_ref()
            .is_some_and(|watch| !matches!(watch.has_changed(), Ok(false)))
            || service.personal_home_changed()
            || service.is_coming_back()
            || service.dependencies().switching.held_login().is_some()
            || !service.serves_account_on(account, &connection)
        {
            return Err(changed_command_home());
        }
        login.verify(&service)
    };
    let reply = CodexRequests::checked(&connection, &verify)
        .request_within(
            ACCOUNT_VOICE_SETTINGS_READ_METHOD,
            &AccountVoiceSettingsReadParams {
                spoken_language: None,
            },
            deadline.saturating_duration_since(Instant::now()),
        )
        .await
        .ok()?;
    if registration.is_none() {
        let registered = driver.registry.live_account_service(account).await.ok()??;
        if !Arc::ptr_eq(&service, &registered) {
            return None;
        }
    }
    verify().ok()?;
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
