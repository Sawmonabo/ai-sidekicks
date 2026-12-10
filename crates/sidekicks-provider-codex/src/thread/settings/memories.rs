//! The keys that carry a session's `Auto memory` switch into a Codex conversation's `config`, and
//! the bare resume that carries them. Codex applies its legacy name of the memories feature after
//! the current one, so where the person's own layers set the legacy name, as Codex's `config/read`
//! reports their origins, the session's On sets it too.

use std::path::Path;

use serde_json::{Map, Value};

use super::compose_codex_bare_thread_resume_params;
use crate::app_server_protocol::ThreadResumeParams;
use crate::config_read::{CodexConfigLayerSource, CodexConfigRead, read_codex_config};
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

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

/// Codex's legacy config path of its memories feature, which Codex applies after
/// [`CODEX_MEMORIES_FEATURE_KEY`], so a value the person's own layers give it decides over that
/// key.
const CODEX_LEGACY_MEMORIES_FEATURE_KEY: &str = "features.memory_tool";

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

/// A session's set `Auto memory` switch as a bare resume carries it, with the session's working
/// folder, where Codex reads the person's layers for the legacy name.
#[derive(Clone, Copy)]
pub(crate) struct CodexMemorySwitch<'folder> {
    /// Whether the switch is On.
    pub(crate) is_on: bool,
    /// The session's working folder.
    pub(crate) working_directory: &'folder Path,
}

impl<'folder> CodexMemorySwitch<'folder> {
    /// The switch `auto_memory` at `working_directory`; `None` where it was never set.
    pub(crate) fn of(auto_memory: Option<bool>, working_directory: &'folder Path) -> Option<Self> {
        auto_memory.map(|is_on| Self {
            is_on,
            working_directory,
        })
    }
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
}

/// The bare `thread/resume` params of `thread_id`, carrying the session's memory switch
/// `memory`, so a conversation the service loads again starts under it; for On, Codex's settings
/// at the session's working folder are read on `connection` first, for the legacy name. Fails as
/// that read fails.
pub(crate) async fn compose_codex_bare_thread_resume_with_memory_switch(
    connection: &CodexAppServerConnection,
    thread_id: String,
    memory: Option<CodexMemorySwitch<'_>>,
) -> Result<ThreadResumeParams, CodexError> {
    let is_legacy_key_set = match memory {
        Some(CodexMemorySwitch {
            is_on: true,
            working_directory,
        }) => {
            let read =
                read_codex_config::<Value>(connection, Some(working_directory), false).await?;
            is_codex_legacy_memories_key_set(&read)
        }
        Some(_) | None => false,
    };
    Ok(ThreadResumeParams {
        config: memory
            .map(|switch| compose_codex_memory_config(Some(switch.is_on), is_legacy_key_set)),
        ..compose_codex_bare_thread_resume_params(thread_id)
    })
}
