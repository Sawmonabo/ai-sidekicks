//! Personal approvals belong to a precise user file and provider position.
//! A declaration, project layer or preflight hash never supplies approval.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use super::{list_failure, listed_rows, refusal};
use crate::config_read::CODEX_CONFIG_FILE_NAME;
use crate::privacy::HookChoice;
use crate::service::hook_listing::{
    CodexHookListTarget, HookAdmission, HookSources, HooksListReply, list_hooks,
};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

#[derive(Default)]
pub(super) struct PersonalHooks {
    admission: Option<Arc<HookAdmission>>,
    changed: Option<CancellationToken>,
    disabled: bool,
    // Include the empty inventory. A loaded thread can keep removed user hooks.
    expected: HashMap<String, Expected>,
    duplicates: HashSet<String>,
}

struct Expected {
    path: String,
    hash: String,
    status: String,
    enabled: bool,
    approval: Option<String>,
}

fn ambiguous() -> CodexError {
    refusal("Codex could not confirm the source of a personal hook.")
}

impl PersonalHooks {
    pub(super) async fn prepare(
        service: &CodexService,
        connection: &CodexAppServerConnection,
        admission: &Arc<HookAdmission>,
    ) -> Result<Self, CodexError> {
        let mut result = Self {
            admission: Some(Arc::clone(admission)),
            ..Self::default()
        };
        let sources = HookSources::selected(service, connection).await?;
        admission.verify(service)?;
        let Some(sources) = sources else {
            return Ok(result);
        };
        let selected = &sources.selection;
        let homes = &sources.homes;
        result.changed = Some(sources.changed.clone());
        result.disabled = selected.disabled;
        if selected.disabled {
            return Ok(result);
        }
        // Ask Codex which user rows survived the managed policy. Keep the
        // entire inventory, including account-only rows without a projection.
        let listed = list_hooks(
            connection,
            CodexHookListTarget::ServiceFolder,
            &result.guards(),
        )
        .await
        .map_err(list_failure)?;
        admission.verify(service)?;
        if listed.data.iter().any(|entry| !entry.errors.is_empty()) {
            return Err(ambiguous());
        }
        for row in listed_rows(&listed, "user")? {
            let path = row.source_path.as_deref().ok_or_else(ambiguous)?;
            let file = homes.hook_file(path).ok_or_else(ambiguous)?;
            if row.is_managed != Some(false) {
                return Err(ambiguous());
            }
            let key = row.key.ok_or_else(ambiguous)?;
            let suffix = HookChoice::position(&key, path).ok_or_else(ambiguous)?;
            let mut expected = Expected {
                path: path.to_owned(),
                hash: row
                    .current_hash
                    .filter(|hash| !hash.is_empty())
                    .ok_or_else(ambiguous)?,
                status: row.trust_status.ok_or_else(ambiguous)?,
                enabled: row.enabled.ok_or_else(ambiguous)?,
                approval: None,
            };
            // An unreadable user layer may have left its old declarations in
            // place. They may only be disabled, never approved.
            if !sources.projected(file) && !(selected.unverified && file == CODEX_CONFIG_FILE_NAME)
            {
                result.expected.insert(key, expected);
                continue;
            }
            let original = homes.hook_path(&selected.files.root, file);
            let original_key = format!("{original}:{suffix}");
            let choice = selected
                .choices
                .get(&original_key)
                .filter(|_| !selected.unverified);
            expected.enabled &=
                !selected.unverified && choice.is_none_or(|state| state.enabled != Some(false));
            expected.approval = choice.and_then(|state| state.trusted_hash.clone());
            if let Some(approval) = &expected.approval {
                expected.status = if *approval == expected.hash {
                    "trusted"
                } else {
                    "modified"
                }
                .to_owned();
            } else if expected.status != "untrusted" {
                // Session flags merge fields. Omitting trusted_hash cannot
                // revoke an account-local approval for this same position.
                expected.enabled = false;
            }
            // A trusted home can be rediscovered as a project only when the
            // actual thread loads. Suppress that second position in advance.
            result.duplicates.insert(original_key);
            result.duplicates.insert(format!(
                "{}:{suffix}",
                homes.hook_path(&homes.personal, file)
            ));
            result.expected.insert(key, expected);
        }
        Ok(result)
    }

    // A changed publication withdraws a queued launch. A thread Codex
    // already loaded still belongs to this login and can be inspected.
    pub(super) fn admission_guards(&self) -> Vec<&CancellationToken> {
        self.admission
            .as_ref()
            .map(|login| login.guards())
            .unwrap_or_default()
    }

    pub(super) fn guards(&self) -> Vec<&CancellationToken> {
        let mut guards = self.admission_guards();
        guards.extend(self.changed.as_ref());
        guards
    }

    pub(super) fn needs_confirmation(&self) -> bool {
        self.changed.is_some()
    }

    pub(super) fn apply(&self, config: &mut Map<String, Value>, state: &mut Map<String, Value>) {
        if self.disabled {
            config.insert("features.hooks".to_owned(), Value::Bool(false));
            config.insert("features.codex_hooks".to_owned(), Value::Bool(false));
        }
        for (key, expected) in &self.expected {
            let mut fields = Map::new();
            if !expected.enabled {
                fields.insert("enabled".to_owned(), Value::Bool(false));
            }
            if let Some(approval) = &expected.approval {
                fields.insert("trusted_hash".to_owned(), Value::String(approval.clone()));
            }
            if !fields.is_empty() {
                state.insert(key.clone(), Value::Object(fields));
            }
        }
        for key in &self.duplicates {
            state.insert(key.clone(), json!({"enabled": false}));
        }
    }

    pub(super) fn confirm(&self, reply: &HooksListReply) -> Result<(), CodexError> {
        let Some(changed) = &self.changed else {
            return Ok(());
        };
        if changed.is_cancelled() {
            return Err(ambiguous());
        }
        for row in listed_rows(reply, "project")? {
            if row
                .key
                .as_ref()
                .is_some_and(|key| self.duplicates.contains(key) || self.expected.contains_key(key))
                && row.enabled != Some(false)
            {
                return Err(refusal(
                    "Codex loaded a personal hook a second time for this project.",
                ));
            }
        }
        let rows = listed_rows(reply, "user")?;
        if self.disabled {
            return if rows.iter().all(|row| row.enabled == Some(false)) {
                Ok(())
            } else {
                Err(refusal("Codex did not disable personal hooks."))
            };
        }
        // listed_rows has already rejected duplicate keys. Matching counts
        // plus matching keys rules out both dropped and retired declarations.
        if rows.len() != self.expected.len() {
            return Err(ambiguous());
        }
        for row in rows {
            let key = row.key.as_ref().ok_or_else(ambiguous)?;
            let expected = self.expected.get(key).ok_or_else(ambiguous)?;
            if row.is_managed != Some(false)
                || row.source_path.as_ref() != Some(&expected.path)
                || row.current_hash.as_ref() != Some(&expected.hash)
                || row.enabled != Some(expected.enabled)
                || row.trust_status.as_ref() != Some(&expected.status)
            {
                return Err(refusal("Codex loaded different personal hook settings."));
            }
        }
        Ok(())
    }
}
