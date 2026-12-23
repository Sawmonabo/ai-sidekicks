//! Read only the names, descriptions and file paths used by the libraries. Providers decide
//! which plugins load. A marketplace manifest can point only inside its own source folder.

use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};

use serde_json::Value;
use sidekicks_contracts::plugin::{PluginCarriedItems, PluginItem, PluginSummary};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_std::yaml::{read_front_matter, split_front_matter};
use walkdir::WalkDir;

use super::PluginRoot;
use crate::inbound_json::decode_inbound_json;

const METADATA_MAX_BYTES: u64 = 2 * 1024 * 1024;

/// A plugin inventory before reading its components.
pub fn empty_items() -> PluginCarriedItems {
    PluginCarriedItems {
        agents: vec![],
        skills: vec![],
        hooks: vec![],
        mcp_servers: vec![],
    }
}

/// An item identified by a nonempty provider name.
pub fn item(name: &str, description: Option<&str>) -> Option<PluginItem> {
    Some(PluginItem {
        name: NonEmptyText::new(name.to_owned())?,
        description: description.map(str::to_owned),
    })
}

/// A hook's trigger in words, keeping a provider's unfamiliar event readable.
pub fn hook(event: &str) -> Option<PluginItem> {
    let words = match event {
        "PreToolUse" | "preToolUse" | "pre_tool_use" => "Before a tool runs",
        "PostToolUse" | "postToolUse" | "post_tool_use" => "After a tool runs",
        "PostToolUseFailure" | "postToolUseFailure" | "post_tool_use_failure" => {
            "When a tool fails"
        }
        "SessionStart" | "sessionStart" | "session_start" => "When a session starts",
        "SessionEnd" | "sessionEnd" | "session_end" => "When a session ends",
        "UserPromptSubmit" | "userPromptSubmit" | "user_prompt_submit" => "When you send a message",
        "SubagentStart" | "subagentStart" | "subagent_start" => "When a sidekick starts",
        "SubagentStop" | "subagentStop" | "subagent_stop" => "When a sidekick finishes",
        "Stop" | "stop" => "When a reply ends",
        _ => {
            let mut words = String::new();
            for character in event.chars() {
                if matches!(character, '-' | '_') {
                    words.push(' ');
                    continue;
                }
                if character.is_uppercase() && !words.is_empty() && !words.ends_with(' ') {
                    words.push(' ');
                }
                if words.is_empty() {
                    words.extend(character.to_uppercase());
                } else {
                    words.extend(character.to_lowercase());
                }
            }
            return item(&words, None);
        }
    };
    item(words, None)
}

/// Resolves a manifest-relative entry, excluding symlinks and traversal outside the package.
pub fn child(folder: &Path, name: &str) -> Option<PathBuf> {
    let mut candidate = folder.to_owned();
    for component in Path::new(name).components() {
        match component {
            Component::CurDir => continue,
            Component::Normal(segment) => candidate.push(segment),
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => return None,
        }
        if candidate.is_symlink() {
            return None;
        }
    }
    Some(candidate)
}

/// Reads a regular plugin file up to the metadata limit. Fails on I/O or size errors.
pub fn read_bytes(path: &Path) -> io::Result<Vec<u8>> {
    if !std::fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other("Expected a regular plugin file."));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(METADATA_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > METADATA_MAX_BYTES {
        return Err(io::Error::other("Plugin metadata exceeds the read limit."));
    }
    Ok(bytes)
}

/// Reads one optional JSON file without following a manifest path outside the installation.
/// Refused and damaged files are reported without logging any of their values.
pub fn metadata(folder: &Path, name: &str) -> Value {
    let Some(path) = child(folder, name) else {
        return Value::Null;
    };
    match read_bytes(&path) {
        Ok(bytes) => match serde_json::from_str(&decode_inbound_json(&bytes)) {
            Ok(record) => record,
            Err(error) => {
                tracing::warn!(line = error.line(), "Invalid plugin metadata");
                Value::Null
            }
        },
        Err(error) if error.kind() == io::ErrorKind::NotFound => Value::Null,
        Err(error) => {
            tracing::warn!(%error, "Cannot read a plugin manifest entry");
            Value::Null
        }
    }
}

/// The folders and files named by the manifest, or the provider's conventional location.
pub fn paths<'a>(field: &'a Value, fallback: &'a str) -> Vec<&'a str> {
    match field {
        Value::Array(values) => values.iter().filter_map(Value::as_str).collect(),
        Value::String(value) => vec![value.as_str()],
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::Object(_) => vec![fallback],
    }
}

fn markdown_item(path: &Path, fallback: &str) -> Option<PluginItem> {
    let text = match read_bytes(path)
        .and_then(|bytes| String::from_utf8(bytes).map_err(io::Error::other))
    {
        Ok(text) => text,
        Err(error) => {
            tracing::warn!(%error, "Cannot read a plugin item");
            return item(fallback, None);
        }
    };
    let record = split_front_matter(&text)
        .ok()
        .flatten()
        .and_then(|front| read_front_matter::<Value>(front.yaml).ok())
        .unwrap_or_default();
    item(
        record["name"].as_str().unwrap_or(fallback),
        record["description"].as_str(),
    )
}

/// Collects the plugin's skill folders and agent files. Run on a blocking thread.
pub fn read_files(
    summary: &PluginSummary,
    folder: &Path,
    manifest: &Value,
    items: &mut PluginCarriedItems,
) -> PluginRoot {
    let mut root = PluginRoot {
        id: summary.id.clone(),
        provider: summary.provider.clone(),
        name: NonEmptyText::new(summary.name.as_str().to_owned())
            .expect("a plugin name is nonempty"),
        folder: folder.to_owned(),
        skills: vec![],
        agents: vec![],
    };
    for key in ["skills", "agents"] {
        for path in paths(&manifest[key], key) {
            let Some(directory) = child(folder, path) else {
                continue;
            };
            if !directory.exists() {
                continue;
            }
            for entry in WalkDir::new(directory)
                .follow_root_links(false)
                .sort_by_file_name()
            {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) => {
                        tracing::warn!(%error, "Cannot list a plugin folder");
                        continue;
                    }
                };
                if !entry.file_type().is_file() {
                    continue;
                }
                let path = entry.path();
                if key == "skills" {
                    if entry.file_name() != "SKILL.md" {
                        continue;
                    }
                    let Some(parent) = path.parent() else {
                        continue;
                    };
                    if root.skills.iter().any(|prior| prior == parent) {
                        continue;
                    }
                    root.skills.push(parent.to_owned());
                    if let Some(name) = parent.file_name().and_then(|name| name.to_str()) {
                        items.skills.extend(markdown_item(path, name));
                    }
                } else if matches!(
                    path.extension().and_then(|extension| extension.to_str()),
                    Some("md" | "toml")
                ) && !root.agents.iter().any(|prior| prior == path)
                {
                    root.agents.push(path.to_owned());
                    if let Some(name) = path.file_stem().and_then(|name| name.to_str()) {
                        items.agents.extend(markdown_item(path, name));
                    }
                }
            }
        }
    }
    root
}
