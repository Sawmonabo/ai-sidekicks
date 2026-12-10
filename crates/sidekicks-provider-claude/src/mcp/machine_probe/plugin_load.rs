//! What Claude Code reports of the plugins the probe's process loads with `--plugin-dir-no-mcp`:
//! its `reload_plugins` answer's `plugins`, the plugins it loaded, each with its folder and its
//! `<name>@inline` source. The answer counts the plugins that failed to load but gives no words
//! for them.

use std::error::Error;
use std::path::Path;

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_provider::lenient_json::{Lenient, LenientList, read_lenient};
use sidekicks_provider::lenient_object;

use crate::mcp::config::ClaudePluginRoot;

// The source Claude Code gives a plugin loaded from a `--plugin-dir-no-mcp` folder, after its
// name.
const INLINE_PLUGIN_SOURCE: &str = "@inline";

/// The plugins one `reload_plugins` answer lists as loaded, in its order.
#[derive(Deserialize)]
pub(super) struct PluginLoadReport {
    #[serde(default, deserialize_with = "read_lenient")]
    plugins: Option<LenientList<LoadedPlugin>>,
}

// One row of `plugins`: the folder it loaded from and its source.
#[derive(Deserialize)]
struct LoadedPlugin {
    #[serde(default, deserialize_with = "read_lenient")]
    path: Option<String>,
    #[serde(default, deserialize_with = "read_lenient")]
    source: Option<String>,
}

lenient_object!(PluginLoadReport, LoadedPlugin);

impl PluginLoadReport {
    /// Reads a `reload_plugins` answer; `None`, with the reason logged, where it is absent, does
    /// not parse, is no object or carries no `plugins` list, since then no plugin is known to have
    /// loaded or failed.
    pub(super) fn read(reply: Option<&RawValue>) -> Option<Self> {
        let Some(reply) = reply else {
            tracing::warn!("Claude Code's reload_plugins answer carried no response");
            return None;
        };
        let mut deserializer = serde_json::Deserializer::from_str(reply.get());
        match <Self as Lenient>::read(&mut deserializer) {
            Ok(Some(report)) if report.plugins.is_some() => Some(report),
            Ok(_) => {
                tracing::warn!("Claude Code's reload_plugins answer listed no plugins");
                None
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "Claude Code's reload_plugins answer could not be read"
                );
                None
            }
        }
    }

    /// Whether Claude Code loaded `plugin`: a `plugins` row names its folder or the name it loads
    /// it under. The probe keeps plugins of one loaded name in separate processes, so that name
    /// points at one plugin.
    pub(super) fn is_loaded(&self, plugin: &ClaudePluginRoot) -> bool {
        let inline_name = format!("{}{INLINE_PLUGIN_SOURCE}", plugin.loaded_name);
        self.plugins
            .iter()
            .flat_map(|plugins| &plugins.0)
            .any(|row| {
                row.path
                    .as_deref()
                    .is_some_and(|path| Path::new(path) == plugin.root)
                    || row.source.as_deref() == Some(inline_name.as_str())
            })
    }
}
