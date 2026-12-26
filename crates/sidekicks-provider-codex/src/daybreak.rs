//! The session’s Daybreak choice and Codex’s model-specific access program for a new turn.

use serde_json::{Map, Value};
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandEntry,
};
use sidekicks_contracts::session::controls::methods::SessionCommandAnswer;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;

use crate::app_server_protocol::{
    CONFIG_VALUE_WRITE_METHOD, ConfigValueWriteParams, CyberAccessProgram, MergeStrategy,
    THREAD_METADATA_UPDATE_METHOD, ThreadMetadataUpdateParams,
};
use crate::capabilities::read_codex_turn_catalog;
use crate::commands::CodexCommandSource;
use crate::config_read::read_codex_config;
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::state::CodexSessionRecord;
use crate::transport::connection::CodexAppServerConnection;

/// The sign-in kinds that support the setting. Codex decides authorization on every request.
#[derive(Clone, Copy)]
pub(crate) enum Access {
    /// An `OpenAI` account.
    ChatGpt,
    /// A key on a service started with explicit support for access programs.
    Key,
}

/// How this service signs in. Fails if its account store cannot be read.
pub(crate) async fn access(
    service: &CodexService,
    account: &ProviderAccountId,
) -> Result<Option<Access>, CodexError> {
    if matches!(
        service.kind(),
        CodexServiceKind::Joined | CodexServiceKind::Terminal
    ) {
        return Ok(None);
    }
    let dependencies = service.dependencies();
    let Some(accounts) = dependencies.provider_accounts.port() else {
        return Ok(None);
    };
    let mode = accounts
        .read_observed_auth_mode(account.clone())
        .await
        .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?;
    Ok(match mode {
        Some(ProviderAuthMode::OauthSubscription) => Some(Access::ChatGpt),
        Some(ProviderAuthMode::ApiKey)
            if dependencies
                .additional_config_overrides
                .iter()
                .rev()
                .find_map(|item| item.strip_prefix("features.api_key_cyber_access_programs="))
                == Some("true") =>
        {
            Some(Access::Key)
        }
        _ => None,
    })
}

/// Programs the selected model advertises, absent when its catalog has no program metadata.
pub(crate) struct Programs {
    preferred: Option<CyberAccessProgram>,
    has_standard: bool,
}

impl Programs {
    /// Reads supported names only, preserving the distinction between an empty list and no list.
    pub(crate) fn read(row: &Map<String, Value>) -> Option<Self> {
        let programs = row
            .get("availableAccessPrograms")?
            .get("cyber")?
            .as_array()?;
        let has = |name: &str| {
            programs
                .iter()
                .any(|program| program.as_str() == Some(name))
        };
        let preferred = if has("daybreakBlue") {
            Some(CyberAccessProgram::DaybreakBlue)
        } else if has("daybreakRed") {
            Some(CyberAccessProgram::DaybreakRed)
        } else {
            None
        };
        Some(Self {
            preferred,
            has_standard: has("standard"),
        })
    }
}

/// Resolves the session choice for this turn only. Never silently drops an enabled setting.
pub(crate) fn choose_program(
    access: Option<Access>,
    enabled: bool,
    programs: Option<Programs>,
    model: &str,
) -> Result<Option<CyberAccessProgram>, CodexError> {
    if enabled && access.is_some() {
        let Some(preferred) = programs.and_then(|programs| programs.preferred) else {
            return Err(CodexError::Transport {
                detail: format!(
                    "Daybreak support for model {model} could not be confirmed by the connected server. Use /daybreak to turn it off, or choose a compatible model and server."
                ),
                cause: None,
            });
        };
        return Ok(Some(preferred));
    }
    Ok((matches!(access, Some(Access::ChatGpt))
        && programs.is_some_and(|programs| programs.has_standard))
    .then_some(CyberAccessProgram::Standard))
}

/// Lists the command using the live conversation or, before it opens, the account default.
pub(crate) async fn command(
    source: &CodexCommandSource,
    binding: &ProviderCommandBinding,
) -> Result<Option<ProviderCommandEntry>, CodexError> {
    if access(&source.service, &source.provider_account_id)
        .await?
        .is_none()
    {
        return Ok(None);
    }
    let connection = source.service.connection()?;
    let (model, enabled) = if let Some((model, enabled)) = &source.daybreak {
        (Some(model.clone()), *enabled)
    } else {
        let read = read_codex_config::<Value>(&connection, None, false).await?;
        (
            read.config
                .get("model")
                .and_then(Value::as_str)
                .map(str::to_owned),
            read.config
                .get("daybreak")
                .and_then(Value::as_bool)
                .unwrap_or_default(),
        )
    };
    let (_, programs) = read_codex_turn_catalog(connection.as_ref(), None, model.as_deref())
        .await
        .map_err(CodexError::Driver)?;
    let action = match programs {
        None => "Manage",
        Some(programs) if programs.preferred.is_none() => "Learn about",
        Some(_) if enabled => "Disable",
        Some(_) => "Enable",
    };
    let description = format!("{action} broader access for cybersecurity work");
    Ok(Some(ProviderCommandEntry::Command {
        declaration: None,
        name: FreeFormText::new("daybreak".to_owned()).expect("a fixed short command"),
        description: Some(FreeFormText::new(description).expect("a fixed short description")),
        argument_hint: None,
        scope: None,
        enabled: None,
        binding: binding.clone(),
        server: None,
        title: None,
    }))
}

async fn change_thread(
    connection: &CodexAppServerConnection,
    thread_id: &str,
    enabled: bool,
) -> Result<(), CodexError> {
    connection
        .request(
            THREAD_METADATA_UPDATE_METHOD,
            &ThreadMetadataUpdateParams {
                thread_id: thread_id.to_owned(),
                daybreak_enabled: Some(enabled),
                git_info: None,
                project_id: None,
            },
        )
        .await?;
    Ok(())
}

/// Stores the choice on the persistent thread and in the managed account home. If the default
/// cannot be saved, put the thread back so a retry asks for the same change.
pub(crate) async fn toggle(
    record: &mut CodexSessionRecord,
) -> Result<SessionCommandAnswer, CodexError> {
    if record.service.kind() != CodexServiceKind::Account
        || access(&record.service, &record.provider_account_id)
            .await?
            .is_none()
    {
        return Ok(SessionCommandAnswer::NotAnswered {});
    }
    let connection = record.service.connection()?;
    let enabled = !record.daybreak_enabled;
    change_thread(&connection, &record.thread_id, enabled).await?;
    if let Err(error) = connection
        .request(
            CONFIG_VALUE_WRITE_METHOD,
            &ConfigValueWriteParams {
                key_path: "daybreak".to_owned(),
                value: Value::Bool(enabled),
                merge_strategy: MergeStrategy::Replace,
                file_path: None,
                expected_version: None,
            },
        )
        .await
    {
        if let Err(rollback) = change_thread(&connection, &record.thread_id, !enabled).await {
            record.daybreak_enabled = enabled;
            return Err(CodexError::Transport {
                detail: format!(
                    "Could not save the Daybreak default ({error}) or restore the conversation setting ({rollback})."
                ),
                cause: None,
            });
        }
        return Err(error);
    }
    record.daybreak_enabled = enabled;
    let state = if enabled { "on" } else { "off" };
    Ok(SessionCommandAnswer::Answered {
        line: Some(format!("Daybreak {state}. Applies to new turns.")),
    })
}
