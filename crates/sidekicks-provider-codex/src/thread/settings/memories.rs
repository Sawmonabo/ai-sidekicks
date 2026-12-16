//! The session's memory switch. Codex applies its legacy feature name after the current one,
//! so a layer that sets the legacy name requires an override of both.

use serde_json::{Map, Value};

use crate::config_read::{CodexConfigLayerSource, CodexConfigRead};

// Codex's name of its memories feature, the one literal both constants below are built from.
macro_rules! codex_memories_feature {
    () => {
        "memories"
    };
}

macro_rules! codex_legacy_memories_feature {
    () => {
        "memory_tool"
    };
}

/// Codex's name of its memories feature, the row its feature list reports the feature under.
pub(crate) const CODEX_MEMORIES_FEATURE: &str = codex_memories_feature!();

/// Codex's config path of its memories feature, off by default, without which a conversation
/// neither reads nor generates memories whatever its two memory keys say.
pub(crate) const CODEX_MEMORIES_FEATURE_KEY: &str = concat!("features.", codex_memories_feature!());

/// Codex's legacy config path of its memories feature, which Codex applies after
/// [`CODEX_MEMORIES_FEATURE_KEY`], so a value the person's own layers give it decides over that
/// key.
const CODEX_LEGACY_MEMORIES_FEATURE_KEY: &str =
    concat!("features.", codex_legacy_memories_feature!());

/// Codex's config path of whether a conversation is given the memories it holds.
pub(crate) const CODEX_USE_MEMORIES_KEY: &str = "memories.use_memories";

/// Codex's config path of whether a conversation feeds the memories Codex generates.
pub(crate) const CODEX_GENERATE_MEMORIES_KEY: &str = "memories.generate_memories";

/// The memory keys a conversation's `config` carries for the switch `auto_memory`: both false for
/// Off; both true for On, with the memories feature turned on for that conversation alone, under
/// its legacy name too where `is_legacy_key_set` says the person's own layers set that name; none
/// where the switch was never set.
pub(crate) fn compose_codex_memory_config(
    auto_memory: Option<bool>,
    is_legacy_key_set: bool,
) -> Map<String, Value> {
    let mut config = Map::new();
    if let Some(switch) = auto_memory {
        config.insert(CODEX_USE_MEMORIES_KEY.to_owned(), Value::Bool(switch));
        config.insert(CODEX_GENERATE_MEMORIES_KEY.to_owned(), Value::Bool(switch));
    }
    if auto_memory == Some(true) {
        config.insert(CODEX_MEMORIES_FEATURE_KEY.to_owned(), Value::Bool(true));
        if is_legacy_key_set {
            config.insert(
                CODEX_LEGACY_MEMORIES_FEATURE_KEY.to_owned(),
                Value::Bool(true),
            );
        }
    }
    config
}

/// Whether the person's own layers, their user or a project layer, set the memories feature's
/// legacy name in what Codex merged for `read`.
pub(crate) fn is_codex_legacy_memories_key_set<Config>(read: &CodexConfigRead<Config>) -> bool {
    read.origins
        .get(CODEX_LEGACY_MEMORIES_FEATURE_KEY)
        .is_some_and(|origin| {
            matches!(
                origin.name.kind.as_str(),
                CodexConfigLayerSource::USER_KIND | CodexConfigLayerSource::PROJECT_KIND
            )
        })
        || read.layers.iter().flatten().any(|layer| {
            layer.name.kind == CodexConfigLayerSource::PROJECT_KIND
                && layer.disabled_reason.is_some()
                && layer.config["features"]
                    .get(codex_legacy_memories_feature!())
                    .is_some()
        })
}
