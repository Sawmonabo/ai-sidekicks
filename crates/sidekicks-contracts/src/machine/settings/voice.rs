//! The gesture is shared by all speech actions. Language and voice are independent choices.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use super::MACHINE_SETTINGS_NAME_MAX_LEN;
use crate::wire::text::FreeFormText;
use crate::wire::{NullableSchema, nullable};

/// Whether Space is held while talking or tapped to start and stop, on every provider.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum VoiceMode {
    /// Held while talking.
    Hold,
    /// Tapped to start and stop.
    Tap,
}

/// Voice preferences across sign-ins. The speaking voice and dictation language default to `null`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VoiceSettings {
    /// How Space works.
    pub mode: VoiceMode,
    /// The app-wide preference, preserved while the provider lacks per-call voice selection.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>")]
    pub call_voice: Option<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>,
    /// The dictation language, a language name the speech service takes.
    #[serde(deserialize_with = "nullable")]
    #[schemars(with = "NullableSchema<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>")]
    pub dictation_language: Option<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>,
}

/// Change only the field edited by this window. The saved speaking voice stays read-only.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub enum VoiceSettingsChange {
    /// The shared gesture for starting speech.
    Mode(VoiceMode),
    /// A chosen language or the provider's default.
    DictationLanguage(
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>")]
        Option<FreeFormText<MACHINE_SETTINGS_NAME_MAX_LEN>>,
    ),
}
