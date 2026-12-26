//! Personal user-layer settings shared by managed Codex homes. Account credentials,
//! project trust, server registrations and provider setup never enter the selection.

use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_platforms::resolve_path_against;
use sidekicks_provider::installation::UpdateSource;
use sidekicks_std::file::bounded_read::read_within_ceiling;

use super::policy;
use crate::config_read::FeatureRequirements;
use crate::thread::settings::memories::{
    CODEX_GENERATE_MEMORIES_KEY, CODEX_LEGACY_MEMORIES_FEATURE, CODEX_LEGACY_MEMORIES_FEATURE_KEY,
    CODEX_MEMORIES_FEATURE, CODEX_MEMORIES_FEATURE_KEY, CODEX_USE_MEMORIES_KEY,
};

const MULTI_AGENT: &str = "features.multi_agent_v2";
const THREAD_LIMIT: &str = "max_concurrent_threads_per_session";

/// Only an absent shared key requests deletion. An unreadable choice never does.
#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
pub(crate) struct Preferences(BTreeMap<String, Value>);

impl Preferences {
    /// Resolve only the selected personal source, outside all managed homes.
    pub(crate) async fn selected_root(data: &Path, personal: &Path) -> io::Result<PathBuf> {
        let root = read_within_ceiling(personal, UpdateSource::profile_location).await?;
        if UpdateSource::is_managed_native_profile(data, &root).await? {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(root)
    }

    /// Project the personal layer on its own disk, before crossing a guest boundary.
    /// Keep Codex's ordering of layers by writing only the corresponding user keys.
    pub(crate) fn read(config: &toml::Table, folder: &Path, home: Option<&Path>) -> Self {
        let mut paths = PersonalPaths {
            folder,
            home,
            remaining: sidekicks_platforms::wsl::MAX_FRAME_BYTES,
        };
        let mut choices = Self::default();
        for name in [
            "model",
            "review_model",
            "model_reasoning_effort",
            "plan_mode_reasoning_effort",
            "model_reasoning_summary",
            "model_verbosity",
            "model_auto_compact_token_limit_scope",
            "personality",
            "service_tier",
            "approvals_reviewer",
            "sandbox_mode",
            "instructions",
            "developer_instructions",
            "compact_prompt",
            "web_search",
        ] {
            choices.select(config, name, |entry| entry.as_str().map(Value::from));
        }
        for name in [
            "model_context_window",
            "model_auto_compact_token_limit",
            "model_post_turn_compact_threshold_percent",
            "project_doc_max_bytes",
            "tool_output_token_limit",
        ] {
            choices.select(config, name, |entry| entry.as_integer().map(Value::from));
        }
        for name in [
            "allow_login_shell",
            "analytics.enabled",
            "feedback.enabled",
            "features.plugins",
            CODEX_MEMORIES_FEATURE_KEY,
            CODEX_LEGACY_MEMORIES_FEATURE_KEY,
            CODEX_GENERATE_MEMORIES_KEY,
            CODEX_USE_MEMORIES_KEY,
            "memories.disable_on_external_context",
            "memories.no_memories_if_mcp_or_web_search",
            "sandbox_workspace_write.network_access",
            "sandbox_workspace_write.exclude_tmpdir_env_var",
            "sandbox_workspace_write.exclude_slash_tmp",
        ] {
            choices.select(config, name, |entry| entry.as_bool().map(Value::from));
        }
        for name in [
            "model_instructions_file",
            "experimental_compact_prompt_file",
        ] {
            choices.select(config, name, |entry| {
                paths.resolve(entry.as_str()?).map(Value::from)
            });
        }
        for name in ["project_doc_fallback_filenames", "project_root_markers"] {
            choices.select(config, name, |entry| {
                let names: Vec<String> = entry.clone().try_into().ok()?;
                Some(json!(names))
            });
        }
        choices.aliased_switch(config, "apps", "connectors");
        choices.aliased_switch(config, "hooks", "codex_hooks");
        // Only declarations belong in the managed file. Each thread gets
        // the matching user approvals for its own provider-reported keys.
        let events = [
            "PreModelRequest",
            "PostModelRequest",
            "PreToolUse",
            "PermissionRequest",
            "PostToolUse",
            "PreCompact",
            "PostCompact",
            "SessionStart",
            "SessionEnd",
            "UserPromptSubmit",
            "SubagentStart",
            "SubagentStop",
            "Stop",
            "Interrupt",
        ];
        // Native discovery parses one TOML table. Filtering out just one
        // malformed event would revive its siblings. Preserve arrays intact
        // for the native decoder and keep hooks.json independent.
        let hooks = config.get("hooks").and_then(toml::Value::as_table);
        let readable = events.iter().all(|event| {
            hooks
                .and_then(|table| table.get(*event))
                .is_none_or(toml::Value::is_array)
        });
        for event in events {
            let entry = hooks
                .filter(|_| readable)
                .and_then(|table| table.get(event));
            choices.0.insert(
                format!("hooks.{event}"),
                entry
                    .and_then(|value| serde_json::to_value(value).ok())
                    .unwrap_or(Value::Null),
            );
        }
        choices.select(config, "apps", policy::apps);
        // V2 counts the lead. Codex adds the lead itself only when it falls back
        // to the agents table. Keep both inputs in their original units.
        choices.select(config, MULTI_AGENT, |entry| {
            if let Some(enabled) = entry.as_bool() {
                return Some(Value::Bool(enabled));
            }
            let fields: MultiAgent = entry.clone().try_into().ok()?;
            serde_json::to_value(fields).ok()
        });
        choices.select(config, "sandbox_workspace_write.writable_roots", |entry| {
            let roots = entry
                .as_array()?
                .iter()
                .map(|root| paths.resolve(root.as_str()?))
                .collect::<Option<Vec<_>>>()?;
            Some(json!(roots))
        });
        choices.select(config, "approval_policy", |entry| {
            if let Some(policy) = entry.as_str() {
                return Some(Value::from(policy));
            }
            let granular: BTreeMap<String, bool> =
                entry.get("granular")?.clone().try_into().ok()?;
            Some(json!({"granular": granular}))
        });
        choices.select(config, "agents", |entry| {
            serde_json::to_value(paths.agents(entry).ok()??).ok()
        });
        choices
    }

    /// Use the same table keys and relative path rules as the managed user layer.
    pub(crate) fn declared_roles(
        config: &toml::Table,
        folder: &Path,
        user_home: &Path,
    ) -> io::Result<BTreeMap<String, Role>> {
        let mut paths = PersonalPaths {
            folder,
            home: Some(user_home),
            remaining: sidekicks_platforms::wsl::MAX_FRAME_BYTES,
        };
        // Codex ignores a mistyped declarations table and still discovers files.
        let Some(entry) = config.get("agents") else {
            return Ok(BTreeMap::new());
        };
        Ok(paths
            .agents(entry)?
            .map(|agents| agents.roles)
            .unwrap_or_default())
    }

    // Codex applies feature names in sorted order, so the last present
    // spelling wins. Keep only the canonical key in the managed layer.
    fn aliased_switch(&mut self, config: &toml::Table, current: &str, alias: &str) {
        let selected = [current, alias]
            .into_iter()
            .filter(|name| {
                config
                    .get("features")
                    .is_some_and(|features| features.get(*name).is_some())
            })
            .max()
            .unwrap_or(current);
        let path = format!("features.{selected}");
        self.select(config, &path, |entry| entry.as_bool().map(Value::from));
        if let Some(value) = self.0.remove(&path) {
            self.0.insert(format!("features.{current}"), value);
            self.0.insert(format!("features.{alias}"), Value::Null);
        }
    }

    fn select(
        &mut self,
        config: &toml::Table,
        name: &str,
        read: impl FnOnce(&toml::Value) -> Option<Value>,
    ) {
        let entry = match name.split_once('.') {
            Some((section, key)) => match config.get(section) {
                Some(toml::Value::Table(table)) => table.get(key),
                Some(_) => return,
                None => None,
            },
            None => config.get(name),
        };
        let choice = match entry {
            Some(entry) => read(entry),
            None => Some(Value::Null),
        };
        if let Some(value) = choice {
            self.0.insert(name.to_owned(), value);
        }
    }

    /// Track only the personal declarations. This digest marks an edit,
    /// never approval to run a command.
    pub(crate) fn hook_declarations(&self) -> Option<[u8; 32]> {
        let mut hasher = blake3::Hasher::new();
        let mut any = false;
        for (key, value) in &self.0 {
            if key.starts_with("hooks.") && !value.is_null() {
                any = true;
                serde_json::to_writer(&mut hasher, &(key, value))
                    .expect("JSON values can be written to a hasher");
            }
        }
        any.then(|| *hasher.finalize().as_bytes())
    }

    /// A project toggle cannot undo a personal opt-out.
    pub(crate) fn hooks_disabled(&self) -> bool {
        self.0.get("features.hooks") == Some(&Value::Bool(false))
    }

    pub(super) fn is_selected(&self) -> bool {
        !self.0.is_empty()
    }

    pub(super) fn includes_section(&self, section: &str) -> bool {
        self.0
            .keys()
            .any(|path| path.split('.').next() == Some(section))
    }

    pub(super) fn has_values(&self) -> bool {
        self.0.values().any(|value| !value.is_null())
    }

    /// Codex validates each feature supplied in a batch, including the
    /// resulting toggle when only a nested limit was edited. Skip conflicting
    /// choices without copying managed pins into user settings.
    pub(super) fn respect_pins(
        &self,
        changes: &mut BTreeMap<String, Value>,
        requirements: &FeatureRequirements,
    ) {
        changes.retain(|key, value| {
            let Some(feature) = key.strip_prefix("features.") else {
                return true;
            };
            let name = feature.split('.').next().unwrap_or(feature);
            let (enabled, pin) = match name {
                "multi_agent_v2" => (
                    self.0.get(MULTI_AGENT).and_then(|selected| {
                        selected.as_bool().or_else(|| selected["enabled"].as_bool())
                    }),
                    requirements.pin(name),
                ),
                CODEX_MEMORIES_FEATURE | CODEX_LEGACY_MEMORIES_FEATURE => (
                    value.as_bool(),
                    requirements.memory_pin().map(|(_, state)| state),
                ),
                "hooks" => (
                    value.as_bool(),
                    requirements
                        .pin(name)
                        .or_else(|| requirements.pin("codex_hooks")),
                ),
                "apps" => (
                    value.as_bool(),
                    requirements
                        .pin("connectors")
                        .or_else(|| requirements.pin(name)),
                ),
                _ => (value.as_bool(), requirements.pin(name)),
            };
            enabled
                .zip(pin)
                .is_none_or(|(requested, required)| requested == required)
        });
    }

    pub(super) fn changes(&self, before: &Value) -> BTreeMap<String, Value> {
        let mut changes = BTreeMap::new();
        for (key, choice) in &self.0 {
            let current = match key.split_once('.') {
                Some((section, key)) => &before[section][key],
                None => &before[key.as_str()],
            };
            if current == choice {
                continue;
            }
            if key == MULTI_AGENT && (current.is_object() || choice.is_object()) {
                // A native bool-to-table merge retains the previous toggle.
                // Remove it first, and never replace unrelated table members.
                if current.is_boolean() {
                    changes.insert(key.clone(), Value::Null);
                }
                for field in ["enabled", THREAD_LIMIT] {
                    let value = if field == "enabled" && choice.is_boolean() {
                        choice
                    } else {
                        &choice[field]
                    };
                    if &current[field] != value {
                        changes.insert(format!("{key}.{field}"), value.clone());
                    }
                }
                continue;
            }
            let mut value = choice.clone();
            if key == "apps" {
                policy::retain_app_links(current, &mut value);
            }
            if current != &value {
                changes.insert(key.clone(), value);
            }
        }
        changes
    }
}

// Codex resolves absolute-path members against the file that declared them.
// Tilde names the login home even with a custom CODEX_HOME. No target is opened.
struct PersonalPaths<'a> {
    folder: &'a Path,
    home: Option<&'a Path>,
    remaining: usize,
}

impl PersonalPaths<'_> {
    fn agents(&mut self, entry: &toml::Value) -> io::Result<Option<Agents>> {
        let Ok(mut agents) = entry.clone().try_into::<Agents>() else {
            return Ok(None);
        };
        for role in agents.roles.values_mut() {
            if let Some(path) = &mut role.config_file {
                *path = self.resolve(path).ok_or(io::ErrorKind::InvalidData)?;
            }
        }
        Ok(Some(agents))
    }

    fn resolve(&mut self, name: &str) -> Option<String> {
        let (base, path) = match Path::new(name).strip_prefix("~") {
            Ok(rest) => (self.home?, rest.to_str()?),
            Err(_) => (self.folder, name),
        };
        let resolved = resolve_path_against(base.to_str()?, path).ok()?;
        // Many short names can share a long prefix. Bound the expanded selection.
        self.remaining = self.remaining.checked_sub(resolved.len())?;
        Some(resolved)
    }
}

#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize)]
struct MultiAgent {
    enabled: Option<bool>,
    max_concurrent_threads_per_session: Option<usize>,
}

// Role keys are open. Copy the declaration, never the contents of its configuration file.
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize)]
struct Agents {
    enabled: Option<bool>,
    max_concurrent_threads_per_session: Option<usize>,
    max_threads: Option<usize>,
    max_depth: Option<i32>,
    default_subagent_model: Option<String>,
    default_subagent_reasoning_effort: Option<String>,
    job_max_runtime_seconds: Option<u64>,
    interrupt_message: Option<bool>,
    #[serde(flatten)]
    roles: BTreeMap<String, Role>,
}

/// An account's role declaration, before reading its optional file.
#[serde_with::skip_serializing_none]
#[derive(Serialize, Deserialize)]
pub(crate) struct Role {
    /// Fallback description when the declared file supplies none.
    pub(crate) description: Option<String>,
    /// Resolved against the configuration that declared this role.
    pub(crate) config_file: Option<String>,
    /// The declaration is ignored when these fail Codex's validation.
    pub(crate) nickname_candidates: Option<Vec<String>>,
}
