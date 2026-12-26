//! Daybreak belongs to the persistent conversation. Its preference grants no program access.

use std::path::Path;

use serde_json::{Map, Value};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::machine::settings::ProviderRowValues;
use sidekicks_contracts::provider::account::record::{ProviderAccountId, ProviderAuthMode};
use sidekicks_contracts::provider::declaration::{
    ObservedProviderOption, ObservedProviderOptions, ProviderDeclarationId, ProviderRow,
    ProviderValue,
};
use sidekicks_contracts::provider::driver::commands::{
    ProviderCommandBinding, ProviderCommandEntry,
};
use sidekicks_contracts::session::controls::methods::SessionCommandAnswer;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::settings::{boolean_choice_row, read_boolean_choice};
use sidekicks_provider::driver::error_causes::actionable_refusal;

use crate::app_server_protocol::{
    CyberAccessProgram, THREAD_METADATA_UPDATE_METHOD, ThreadMetadataUpdateParams,
};
use crate::capabilities::read_daybreak_availability;
use crate::commands::CodexCommandSource;
use crate::config_read::{
    CodexEndpointConfig, OPENAI_PROVIDER_ID, read_codex_config, read_feature_switch,
};
use crate::service::home::CodexServiceKind;
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::establishment::mcp_read::CodexCall;
use crate::session::state::CodexSessionRecord;
use crate::thread::view::{
    CodexThreadReading, CodexThreadView, read_thread, request_thread_reading,
};
use crate::transport::connection::{CODEX_REQUEST_TIMEOUT, CodexAppServerConnection};

const KEY_FEATURE: &str = "api_key_cyber_access_programs";
const DEFAULT: bool = false;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    ChatGpt,
    Key,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Preference {
    #[default]
    Unset,
    Saved(bool),
    // A write can commit before its answer fails. Neither value is safe to assume.
    Unconfirmed,
}

impl From<Option<bool>> for Preference {
    fn from(value: Option<bool>) -> Self {
        value.map_or(Self::Unset, Self::Saved)
    }
}

/// A local refusal should keep its next step in the typed reply and in run recovery.
pub(crate) fn refused(detail: &str) -> CodexError {
    CodexError::Driver(
        actionable_refusal(
            &crate::DESCRIPTOR.provider_id(),
            detail,
            RefusalCode::SessionChangeRefused,
            std::io::Error::other(detail.to_owned()),
        )
        .into(),
    )
}

/// The thread's own choice, including absent metadata, and its current eligibility.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Daybreak {
    preference: Preference,
    access: Option<Access>,
}

impl Daybreak {
    /// Use the actual opening reply. A failed eligibility check never turns the preference off.
    pub(crate) async fn read(
        service: &CodexService,
        account: &ProviderAccountId,
        connection: &CodexAppServerConnection,
        thread: &CodexThreadView,
        folder: &Path,
    ) -> Self {
        Self {
            preference: thread.daybreak_enabled.into(),
            access: access(service, account, connection, &thread.id, Some(folder))
                .await
                .inspect_err(report_access_error)
                .unwrap_or_default(),
        }
    }

    /// The inspector shows only a confirmed value for a session that can use it.
    pub(crate) fn observed(self) -> Option<ObservedProviderOptions> {
        self.access?;
        let Preference::Saved(enabled) = self.preference else {
            return None;
        };
        Some(
            ObservedProviderOptions::new(vec![ObservedProviderOption {
                id: row_id(),
                value: ProviderValue::Switch(enabled),
                is_available: true,
            }])
            .expect("one observed setting"),
        )
    }

    /// Whether a turn needs the selected model's program list.
    pub(crate) fn can_use(self) -> bool {
        self.access.is_some()
    }

    /// Select the program for this turn. Refuse a model that cannot confirm the requested access.
    pub(crate) fn choose_program(
        self,
        programs: Option<Programs>,
        model: &str,
    ) -> Result<Option<CyberAccessProgram>, CodexError> {
        if self.preference == Preference::Saved(true) {
            if !self.can_use() {
                return Err(refused(
                    "Daybreak requires the OpenAI provider with either ChatGPT sign-in or an API key \
                     with Daybreak support enabled. Turn it off to continue.",
                ));
            }
            let Some(preferred) = programs.and_then(|programs| programs.preferred) else {
                return Err(refused(&format!(
                    "Daybreak support for model {model} could not be confirmed by the connected \
                     server. Use /daybreak to turn it off, or choose a compatible model and server."
                )));
            };
            return Ok(Some(preferred));
        }
        Ok((self.access == Some(Access::ChatGpt)
            && programs.is_some_and(|programs| programs.has_standard))
        .then_some(CyberAccessProgram::Standard))
    }
}

/// Programs the selected model advertises, absent when its catalog has no program metadata.
pub(crate) struct Programs {
    preferred: Option<CyberAccessProgram>,
    has_standard: bool,
}

impl Programs {
    /// Whether this model offers a recognized Daybreak program.
    pub(crate) fn offers_daybreak(&self) -> bool {
        self.preferred.is_some()
    }

    /// Reads supported names only, without treating an empty list as a denial.
    pub(crate) fn read(row: &Map<String, Value>) -> Option<Self> {
        let programs = row
            .get("availableAccessPrograms")?
            .get("cyber")?
            .as_array()?;
        if programs.is_empty()
            || programs
                .iter()
                .any(|entry| entry.as_str().is_none_or(str::is_empty))
        {
            return None;
        }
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

fn row_id() -> ProviderDeclarationId {
    ProviderDeclarationId::new("daybreak".to_owned()).expect("a valid setting id")
}

/// The one default for new sessions across places and accounts.
pub(crate) fn setting(rows: &ProviderRowValues) -> ProviderRow {
    boolean_choice_row(
        rows,
        row_id(),
        "Daybreak",
        "Broader access for cybersecurity work in new sessions",
        Some(DEFAULT),
    )
}

/// Only a new persistent thread reads the shared choice.
pub(crate) fn initial_choice(rows: &ProviderRowValues) -> bool {
    read_boolean_choice(rows, &row_id()).unwrap_or(DEFAULT)
}

impl CodexSessionRecord {
    /// Drop stale eligibility immediately, keeping the native preference intact.
    pub(crate) fn invalidate_daybreak(&mut self) {
        self.daybreak.access = None;
    }

    /// Reconcile before either an inverse action or a new program selection.
    async fn reconcile_daybreak(
        &mut self,
        connection: &CodexAppServerConnection,
    ) -> Result<(), CodexError> {
        if self.daybreak.preference == Preference::Unconfirmed {
            let saved = read_saved_thread(connection, &self.thread_id).await?;
            let Some(enabled) = saved.daybreak_enabled else {
                return Err(refused(
                    "Codex could not confirm the Daybreak setting. Reopen this conversation and try again.",
                ));
            };
            self.daybreak.preference = Preference::Saved(enabled);
        }
        Ok(())
    }

    /// Refresh for the dial making this request. An unknown entitlement can never grant access.
    pub(crate) async fn prepare_daybreak(
        &mut self,
        connection: &CodexAppServerConnection,
    ) -> Result<(), CodexError> {
        self.reconcile_daybreak(connection).await?;
        self.refresh_daybreak(connection).await;
        Ok(())
    }

    async fn refresh_daybreak(&mut self, connection: &CodexAppServerConnection) {
        self.daybreak.access = access(
            &self.service,
            &self.provider_account_id,
            connection,
            &self.thread_id,
            Some(&self.thread_settings.working_directory),
        )
        .await
        .inspect_err(report_access_error)
        .unwrap_or_default();
    }

    /// Optional facts may be absent without failing the surrounding operation.
    pub(crate) async fn observe_daybreak(&mut self) {
        match self.service.connection() {
            Ok(connection) => self.refresh_daybreak(&connection).await,
            Err(_) => self.invalidate_daybreak(),
        }
    }
}

async fn read_saved_thread(
    connection: &CodexAppServerConnection,
    thread: &str,
) -> Result<CodexThreadReading, CodexError> {
    request_thread_reading(connection, thread, CODEX_REQUEST_TIMEOUT)
        .await?
        .filter(|saved| saved.id.as_deref() == Some(thread))
        .ok_or_else(|| refused("Codex did not confirm this conversation's Daybreak setting."))
}

/// Optional access discovery must not hide unrelated commands or fail an opening.
pub(crate) fn report_access_error(error: &CodexError) {
    tracing::warn!(
        error = error as &(dyn std::error::Error + 'static),
        "Codex could not confirm Daybreak eligibility"
    );
}

async fn access(
    service: &CodexService,
    account: &ProviderAccountId,
    connection: &CodexAppServerConnection,
    thread: &str,
    folder: Option<&Path>,
) -> Result<Option<Access>, CodexError> {
    if service.kind() != CodexServiceKind::Account
        || !service.serves_account_on(account, connection)
    {
        return Ok(None);
    }
    let Some(provider) = service.thread_model_provider(thread) else {
        return Ok(None);
    };
    program_access(
        service,
        account,
        connection,
        Some(thread),
        &provider,
        folder,
    )
    .await
}

async fn program_access(
    service: &CodexService,
    account: &ProviderAccountId,
    connection: &CodexAppServerConnection,
    thread: Option<&str>,
    provider: &str,
    folder: Option<&Path>,
) -> Result<Option<Access>, CodexError> {
    let dependencies = service.dependencies();
    let Some(accounts) = dependencies.provider_accounts.port() else {
        return Ok(None);
    };
    let mode = accounts
        .read_observed_auth_mode(account.clone())
        .await
        .map_err(|error| CodexError::Driver(DriverError::Internal(error)))?;
    let is_key = dependencies.switching.uses_key(service, account);
    let access = match mode {
        Some(ProviderAuthMode::OauthSubscription) if !is_key => Access::ChatGpt,
        Some(ProviderAuthMode::ApiKey) if is_key => Access::Key,
        _ => return Ok(None),
    };
    if provider != OPENAI_PROVIDER_ID || is_key {
        let read = read_codex_config::<CodexEndpointConfig>(connection, folder, false).await?;
        if !read.config.supports_cyber_access_programs(provider) {
            return Ok(None);
        }
        // Require both the launch flag and the thread's effective feature under policy.
        if is_key
            && (!read.config.key_programs_enabled()
                || !read
                    .origins
                    .get(&format!("features.{KEY_FEATURE}"))
                    .is_some_and(|origin| origin.name.kind == "sessionFlags")
                || read_feature_switch(connection, thread.map(str::to_owned), KEY_FEATURE).await?
                    != Some(true))
        {
            return Ok(None);
        }
    }
    Ok((service.serves_account_on(account, connection)
        && thread.is_none_or(|id| service.thread_model_provider(id).as_deref() == Some(provider)))
    .then_some(access))
}

/// Only the recorded home can answer a dormant conversation's preference.
#[derive(Clone, PartialEq, Eq)]
pub(crate) enum CommandThread {
    /// A live view follows changes to this exact thread.
    Live(String, Daybreak),
    /// The account or switching service holds this persisted conversation.
    Stored(String),
    /// The switching home is down. The account can only report its own eligibility.
    Dormant,
}

/// The displayed action is advisory. A press resumes the session and checks it again.
pub(crate) async fn command(
    source: &CodexCommandSource,
    binding: &ProviderCommandBinding,
) -> Result<Option<ProviderCommandEntry>, CodexError> {
    let Some(target) = &source.daybreak else {
        return Ok(None);
    };
    let service = &source.service;
    let account = &source.provider_account_id;
    let Some(connection) = source.connection.upgrade() else {
        return Ok(None);
    };
    if !matches!(
        service.kind(),
        CodexServiceKind::Account | CodexServiceKind::Transient
    ) || !service.serves_account_on(account, &connection)
    {
        return Ok(None);
    }
    let _payer = service.hold_payer(account, &connection)?;
    let folder = source.working_directory.as_deref().map(Path::new);
    let (choice, provider, live) = match target {
        CommandThread::Live(thread, daybreak) => (
            daybreak.preference,
            service.thread_model_provider(thread),
            Some(thread.as_str()),
        ),
        CommandThread::Stored(thread) => {
            let saved = read_saved_thread(&connection, thread).await?;
            (saved.daybreak_enabled.into(), saved.model_provider, None)
        }
        CommandThread::Dormant => {
            let config =
                read_codex_config::<CodexEndpointConfig>(connection.as_ref(), folder, false)
                    .await?;
            (
                Preference::Unset,
                Some(config.config.provider_id().to_owned()),
                None,
            )
        }
    };
    let action = if choice == Preference::Saved(true) {
        "Disable"
    } else if choice == Preference::Unconfirmed {
        "Manage"
    } else {
        let Some(provider) = provider.as_deref() else {
            return Ok(None);
        };
        if program_access(service, account, &connection, live, provider, folder)
            .await?
            .is_none()
        {
            return Ok(None);
        }
        if matches!(target, CommandThread::Dormant) {
            "Manage"
        } else {
            match read_daybreak_availability(connection.as_ref().into(), provider)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        error = &error as &(dyn std::error::Error + 'static),
                        "Codex could not report Daybreak program availability"
                    );
                    None
                }) {
                Some(true) => "Enable",
                Some(false) => "Learn about",
                None => "Manage",
            }
        }
    };
    if !service.serves_account_on(account, &connection)
        || live.is_some_and(|thread| service.thread_model_provider(thread) != provider)
    {
        return Ok(None);
    }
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

/// Save only on the addressed conversation. A missing or contradictory confirmation
/// cannot acknowledge a change, even if the request itself succeeded.
pub(crate) async fn toggle(
    record: &mut CodexSessionRecord,
) -> Result<SessionCommandAnswer, CodexError> {
    let connection = record.service.connection()?;
    let _payer = record
        .service
        .hold_payer(&record.provider_account_id, &connection)?;
    if record.service.kind() != CodexServiceKind::Account {
        return Err(refused("Open a Codex conversation to use /daybreak."));
    }
    record.reconcile_daybreak(&connection).await?;
    let enabled = record.daybreak.preference != Preference::Saved(true);
    if enabled {
        record.refresh_daybreak(&connection).await;
        if !record.daybreak.can_use() {
            return Err(refused(
                "Daybreak requires the OpenAI provider with either ChatGPT sign-in or an API key \
                 with Daybreak support enabled.",
            ));
        }
    }
    let service = &record.service;
    let call = CodexCall::new(service, &record.provider_account_id, &connection)?;
    if enabled {
        let provider = service
            .thread_model_provider(&record.thread_id)
            .ok_or_else(|| {
                refused("Codex could not confirm the model provider for this conversation.")
            })?;
        match read_daybreak_availability(connection.as_ref().into(), &provider)
            .await
            .map_err(CodexError::Driver)?
        {
            Some(false) => {
                return Err(refused(
                    "Daybreak is not available for this account. Apply at \
                 https://openai.com/form/enterprise-trusted-access-for-cyber/. Learn more at \
                 https://help.openai.com/en/articles/20001326.",
                ));
            }
            None => {
                return Err(refused(
                    "Daybreak availability could not be determined from the connected host's model catalog.",
                ));
            }
            Some(true) => {}
        }
        call.check()?;
        if service.thread_model_provider(&record.thread_id).as_ref() != Some(&provider) {
            return Err(refused(
                "The Codex model provider changed. Try /daybreak again.",
            ));
        }
    }
    record.daybreak.preference = Preference::Unconfirmed;
    let reply = connection
        .request(
            THREAD_METADATA_UPDATE_METHOD,
            &ThreadMetadataUpdateParams {
                thread_id: record.thread_id.clone(),
                daybreak_enabled: Some(enabled),
                git_info: None,
                project_id: None,
            },
        )
        .await?;
    call.check()?;
    let thread = read_thread(&reply, THREAD_METADATA_UPDATE_METHOD)?;
    if thread.id != record.thread_id || thread.daybreak_enabled.is_none() {
        return Err(refused(
            "Codex did not confirm the Daybreak change. Check this conversation before trying again.",
        ));
    }
    record.daybreak.preference = thread.daybreak_enabled.into();
    if thread.daybreak_enabled != Some(enabled) {
        return Err(refused("Codex did not apply the Daybreak change."));
    }
    let state = if enabled { "on" } else { "off" };
    Ok(SessionCommandAnswer::Answered {
        line: Some(format!("Daybreak {state}. Applies to new turns.")),
    })
}
