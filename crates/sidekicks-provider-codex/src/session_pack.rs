//! Thread-local visibility of the plugins installed on a shared account and native skills
//! disabled in the app. Every turn reads the full exclusion set as its request is serialized.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Serialize, Serializer};
use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_pack::SkillPack;
use sidekicks_provider::driver::skill::SkillLoadReport;

use crate::app_server_protocol::THREAD_SETTINGS_UPDATE_METHOD;
use crate::commands::request_skills;
use crate::lifecycle::CodexDriver;
use crate::service::registry::CodexServiceRegistry;
use crate::session::calls::call_codex_session;
use crate::session::errors::CodexError;
use crate::session::fork::config_change::CodexConfigForks;
use crate::session::inbound::CodexSessionCall;
use crate::session::state::CodexSessionRecord;

/// Serializes the latest exclusions, including plugins installed since the turn was prepared.
pub(crate) fn serialize_exclusions<S: Serializer>(
    pack: &SkillPack,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    pack.disabled_plugin_ids().serialize(serializer)
}

/// Applies only the session's own overrides. Codex merges the plugin table by plugin ID.
pub(crate) fn apply_skill_config(config: &mut Map<String, Value>, pack: &SkillPack) {
    let plugins: Map<_, _> = pack
        .disabled_plugin_ids()
        .into_iter()
        .map(|id| (id, json!({"enabled":false})))
        .collect();
    if !plugins.is_empty() {
        config.insert("plugins".to_owned(), Value::Object(plugins));
    }
    if !pack.disabled_paths.is_empty() {
        let disabled: Vec<_> = pack
            .disabled_paths
            .iter()
            .map(|path| json!({"path":path,"enabled":false}))
            .collect();
        config.insert("skills".to_owned(), json!({"config":disabled}));
    }
}

/// Reloads a changed pack on the session's task. Only native switches and helper roles need a
/// config fork, which the session takes at its next idle moment.
pub(crate) async fn refresh_session(
    record: &mut CodexSessionRecord,
    forks: &Arc<CodexConfigForks>,
    services: &CodexServiceRegistry,
    force_reload: bool,
) -> Result<bool, CodexError> {
    let connection = record.service.connection()?;
    let account = &record.provider_account_id;
    let service = &record.service;
    let pack = service
        .load_skill_pack(record.session_id, account, &connection)
        .await?;
    let prior = &record.thread_settings.skill_pack;
    let changed = pack.revision != prior.revision;
    let needs_fork = pack.disabled_paths != prior.disabled_paths;
    let disabled = pack.disabled_plugin_ids();
    let update = changed || record.excluded_plugin_count != disabled.len();
    if update || force_reload {
        let _payer = service.hold_payer(account, &connection)?;
        if update {
            let params = json!({"threadId":record.thread_id,"disabledPluginIds":disabled});
            connection
                .request(THREAD_SETTINGS_UPDATE_METHOD, &params)
                .await?;
            record.excluded_plugin_count = disabled.len();
        }
        if changed || force_reload {
            let folder = record
                .thread_settings
                .working_directory
                .to_string_lossy()
                .into_owned();
            request_skills(&connection, Some(folder), true).await?;
            record.thread_settings.skill_pack = pack;
        }
    }
    let native = crate::agent_list::native_agents_changed(record, services).await;
    let callbacks = crate::agent_list::refresh_callback_agents(record).await;
    // A failed callback listing must not discard an owed change to memory access.
    if needs_fork || matches!(native, Ok(true)) || matches!(callbacks, Ok(true)) {
        forks.owe(record);
    }
    let native = native?;
    let callbacks = callbacks?;
    Ok(force_reload || changed || native || callbacks)
}

impl CodexDriver {
    /// Refreshes each loaded conversation, including those running on their own agent binding.
    pub(crate) async fn refresh_packs(&self, force_reload: bool) -> Result<(), DriverError> {
        let mut first_failure = None;
        for service in self.registry.services() {
            for session in service.attached_sessions() {
                let session_id = session.session_id();
                let result =
                    call_codex_session(&session, |reply| CodexSessionCall::RefreshSkills {
                        force_reload,
                        reply,
                    })
                    .await;
                match result {
                    Ok(Ok(true)) => self.sessions.provider_commands.refresh(session_id),
                    Ok(Ok(false)) => {}
                    Err(error) | Ok(Err(error)) => {
                        tracing::error!(%error,%session_id,"could not update Codex's session pack");
                        first_failure.get_or_insert(error);
                    }
                }
            }
        }
        first_failure.map_or(Ok(()), |error| Err(error.into()))
    }

    /// Reads load errors and disabled files from a running account service without starting a
    /// service solely to scan the skill library.
    pub(crate) async fn read_skill_reports(
        &self,
        folder: PathBuf,
        place: Option<sidekicks_contracts::place::WslPlace>,
        account: Option<ProviderAccountId>,
        force_reload: bool,
    ) -> Result<Vec<SkillLoadReport>, DriverError> {
        let Some(current) = account else {
            return Ok(Vec::new());
        };
        let Some(service) = self.registry.services().into_iter().find(|service| {
            service
                .dependencies()
                .guest
                .as_ref()
                .map(|guest| &guest.place)
                == place.as_ref()
                && service.serves_account(&current)
        }) else {
            return Ok(Vec::new());
        };
        let connection = service.connection()?;
        let _payer = service.hold_payer(&current, &connection)?;
        let reply = request_skills(
            &connection,
            Some(folder.to_string_lossy().into_owned()),
            force_reload,
        )
        .await?;
        let mut reports = Vec::new();
        let Some(groups) = reply.get("data").and_then(Value::as_array) else {
            return Err(CodexError::Transport {
                detail: "Codex returned no skill listing".to_owned(),
                cause: None,
            }
            .into());
        };
        for group in groups {
            for row in group
                .get("skills")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let Some(path) = row.get("path").and_then(Value::as_str)
                    && row.get("pluginId").and_then(Value::as_str).is_none()
                {
                    reports.push(SkillLoadReport {
                        path: PathBuf::from(path),
                        enabled: row.get("enabled").and_then(Value::as_bool),
                        error: None,
                    });
                }
            }
            for error in group
                .get("errors")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let (Some(path), Some(reason)) = (
                    error.get("path").and_then(Value::as_str),
                    error.get("message").and_then(Value::as_str),
                ) {
                    reports.push(SkillLoadReport {
                        path: PathBuf::from(path),
                        enabled: None,
                        error: Some(reason.to_owned()),
                    });
                }
            }
        }
        Ok(reports)
    }
}

/// Accepts only this session's managed plugins and native paths that the app has left on.
pub(crate) fn visible(skill: &Map<String, Value>, pack: &SkillPack) -> bool {
    if skill
        .get("pluginId")
        .and_then(Value::as_str)
        .is_some_and(|id| pack.excludes(id))
    {
        return false;
    }
    !skill
        .get("path")
        .and_then(Value::as_str)
        .is_some_and(|path| {
            pack.disabled_paths
                .iter()
                .any(|disabled| disabled == Path::new(path))
        })
}
