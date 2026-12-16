//! The account supplies both its available voices and the effective default.

use serde::Deserialize;
use serde_json::Value;
use sidekicks_contracts::voice::VoiceListResponse;
use sidekicks_contracts::wire::text::NonEmptyText;
use std::path::Path;

use crate::app_server_protocol::{
    THREAD_REALTIME_LIST_VOICES_METHOD, ThreadRealtimeListVoicesParams,
};
use crate::config_read::read_codex_config;
use crate::session::errors::CodexError;
use crate::transport::connection::{CodexAppServerConnection, read_codex_object, unreadable_reply};

#[derive(Deserialize)]
struct Reply {
    voices: Voices,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Voices {
    v1: Vec<NonEmptyText>,
    default_v1: NonEmptyText,
}

pub(super) struct Settings {
    pub(super) list: VoiceListResponse,
    pub(super) model: String,
}

/// Reads a pick in the conversation's own project, or the current account for the settings page.
pub(super) async fn settings(
    connection: &CodexAppServerConnection,
    folder: Option<&Path>,
) -> Result<Settings, CodexError> {
    let params: ThreadRealtimeListVoicesParams = serde_json::from_value(serde_json::json!({}))
        .expect("the voice list takes an empty object");
    let (reply, config) = tokio::try_join!(
        connection.request(THREAD_REALTIME_LIST_VOICES_METHOD, &params),
        read_codex_config::<Value>(connection, folder, false)
    )?;
    let voices = read_codex_object::<Reply>(reply.get())
        .ok_or_else(|| unreadable_reply(THREAD_REALTIME_LIST_VOICES_METHOD))?
        .voices;
    let picked = config
        .config
        .pointer("/realtime/voice")
        .and_then(Value::as_str);
    let default_voice = voices
        .v1
        .iter()
        .find(|voice| Some(voice.as_str()) == picked)
        .cloned()
        .unwrap_or(voices.default_v1);
    let model = config
        .config
        .pointer("/realtime/model")
        .or_else(|| config.config.get("experimental_realtime_ws_model"))
        .and_then(Value::as_str)
        .unwrap_or("gpt-live-1-codex")
        .to_owned();
    Ok(Settings {
        list: VoiceListResponse {
            voices: voices.v1,
            default_voice,
        },
        model,
    })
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
