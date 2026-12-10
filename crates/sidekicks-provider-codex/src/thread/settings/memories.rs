//! The keys that carry a session's `Auto memory` switch into a Codex conversation's `config`, and
//! the bare resume that carries them.

use serde_json::{Map, Value};

use super::compose_codex_bare_thread_resume_params;
use crate::app_server_protocol::ThreadResumeParams;

// Codex's name of its memories feature, the one literal both constants below are built from.
macro_rules! codex_memories_feature {
    () => {
        "memories"
    };
}

/// Codex's name of its memories feature, the row its feature list reports the feature under.
pub(crate) const CODEX_MEMORIES_FEATURE: &str = codex_memories_feature!();

/// Codex's config path of its memories feature, off by default, without which a conversation
/// neither reads nor generates memories whatever its two memory keys say.
pub(crate) const CODEX_MEMORIES_FEATURE_KEY: &str = concat!("features.", codex_memories_feature!());

/// Codex's config path of whether a conversation is given the memories it holds.
pub(crate) const CODEX_USE_MEMORIES_KEY: &str = "memories.use_memories";

/// Codex's config path of whether a conversation feeds the memories Codex generates.
pub(crate) const CODEX_GENERATE_MEMORIES_KEY: &str = "memories.generate_memories";

/// The memory keys a conversation's `config` carries for the switch `auto_memory`: both false for
/// Off; both true for On, with the memories feature turned on for that conversation alone; none
/// where the switch was never set.
pub(crate) fn compose_codex_memory_config(auto_memory: Option<bool>) -> Map<String, Value> {
    let mut config = Map::new();
    if let Some(switch) = auto_memory {
        config.insert(CODEX_USE_MEMORIES_KEY.to_owned(), Value::Bool(switch));
        config.insert(CODEX_GENERATE_MEMORIES_KEY.to_owned(), Value::Bool(switch));
    }
    if auto_memory == Some(true) {
        config.insert(CODEX_MEMORIES_FEATURE_KEY.to_owned(), Value::Bool(true));
    }
    config
}

/// The bare `thread/resume` params of `thread_id`, carrying the session's memory switch
/// `auto_memory`, so a conversation the service loads again starts under it.
pub(crate) fn compose_codex_bare_thread_resume_with_memory_switch(
    thread_id: String,
    auto_memory: Option<bool>,
) -> ThreadResumeParams {
    ThreadResumeParams {
        config: auto_memory.map(|switch| compose_codex_memory_config(Some(switch))),
        ..compose_codex_bare_thread_resume_params(thread_id)
    }
}
