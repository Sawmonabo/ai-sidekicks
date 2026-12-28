//! The Codex leg of the output-speed axis: the service tier a thread and each turn carry, resolved
//! against the model's catalog row, preserving carried Flex. The tier
//! the thread declares back; and the per-run report of the tier each turn settled at.

use std::future::Future;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;
use serde_json::value::RawValue;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::driver::output_speed::{
    OutputSpeedKind, ProviderOutputSpeedLevel, ProviderOutputSpeedState,
};
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::declared_output_speed::{DeclaredOutputSpeed, read_declared_output_speed};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::error_causes::ProviderAxisInvalid;

use crate::DESCRIPTOR;
use crate::app_server_protocol::{
    ITEM_STARTED_METHOD, THREAD_SETTINGS_UPDATED_METHOD, TURN_COMPLETED_METHOD,
};
use crate::capabilities::{find_codex_model_row, read_codex_turn_catalog};
use crate::config_read::{
    CodexEndpointConfig, OPENAI_PROVIDER_ID, read_codex_config, read_feature_switches,
};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::state::{CodexSessionRecord, CodexUnsettledOutputSpeedRun};
use crate::transport::connection::{CodexAppServerConnection, CodexRequests, read_codex_object};

/// Flex is independent of both acceleration switches.
pub(crate) const FLEX: &str = "flex";
/// `UltraFast` has its own switch.
pub(crate) const ULTRAFAST: &str = "ultrafast";

/// The tier one run settled at, for the run engine to compare with the level it asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CodexSettledOutputSpeed {
    /// The session.
    pub(crate) session_id: SessionId,
    /// The run.
    pub(crate) run_id: RunId,
    /// The account the session runs on.
    pub(crate) provider_account_id: ProviderAccountId,
    /// The tier the thread declared.
    pub(crate) state: ProviderOutputSpeedState,
}

/// A reply or settings notice member that may carry `serviceTier`, absent, `null` or a tier.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ServiceTierCarrier {
    #[serde(default, with = "serde_with::rust::double_option")]
    #[expect(
        clippy::option_option,
        reason = "a reply with no tier declares nothing, where a `null` tier declares standard"
    )]
    service_tier: Option<Option<Value>>,
}

/// The members of a frame the speed report reads.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpeedFrame {
    thread_id: Option<String>,
    turn_id: Option<String>,
    thread_settings: Option<Box<RawValue>>,
    turn: Option<SpeedFrameTurn>,
}

#[derive(Deserialize)]
struct SpeedFrameTurn {
    id: Option<String>,
}

/// The `serviceTier` member a thread or turn request carries for `level`: none with no level held,
/// so Codex keeps its own tier; `null` for standard, the wire's way to clear the tier, since an
/// omitted member leaves it unchanged; otherwise the tier id itself.
#[expect(
    clippy::option_option,
    reason = "absent, `null` and a tier are three meanings the wire keeps apart"
)]
pub(crate) fn compose_codex_service_tier(level: Option<&str>) -> Option<Option<String>> {
    level.map(|level| (level != DESCRIPTOR.standard_output_speed).then(|| level.to_owned()))
}

/// Keep the catalog order and apply both service gates in one read on the same connection.
/// Leave only independently available tiers when feature settings are unavailable.
pub(crate) async fn filter_enabled_tiers(
    connection: CodexRequests<'_>,
    thread_id: Option<String>,
    models: &mut [ProviderModel],
) {
    if !models.iter().any(|row| {
        row.output_speed_levels
            .iter()
            .flatten()
            .any(|level| needs_speed_catalog(Some(level.id.as_str())))
    }) {
        return;
    }
    let [fast, ultrafast] =
        read_feature_switches(connection, thread_id, ["fast_mode", "ultrafast_mode"])
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Codex could not confirm enabled speed tiers"
                );
                [None, None]
            });
    for row in models {
        if let Some(levels) = &mut row.output_speed_levels {
            levels.retain(|level| {
                level.kind == OutputSpeedKind::Standard
                    || match level.id.as_str() {
                        FLEX => true,
                        ULTRAFAST => ultrafast == Some(true),
                        _ => fast == Some(true),
                    }
            });
        }
    }
}

/// Prefer the provider a thread actually loaded. Without a live reading the account's
/// configured default can establish eligibility for unlisted Flex on a key.
pub(crate) async fn model_provider(
    connection: CodexRequests<'_>,
    service: &CodexService,
    account: &ProviderAccountId,
    thread_id: Option<&str>,
    folder: Option<&Path>,
) -> Option<String> {
    if let Some(id) = thread_id.and_then(|thread| service.thread_model_provider(thread)) {
        return Some(id);
    }
    if !service.dependencies().switching.uses_key(service, account) {
        return None;
    }
    match read_codex_config::<CodexEndpointConfig>(connection, folder, false).await {
        Ok(read) => Some(read.config.provider_id().to_owned()),
        Err(error) => {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "Codex could not confirm eligibility for unlisted Flex"
            );
            None
        }
    }
}

/// Codex permits an unadvertised Flex request only on its built-in provider with a key.
pub(crate) fn allow_unlisted_flex(
    service: &CodexService,
    account: &ProviderAccountId,
    provider: Option<&str>,
    models: &mut [ProviderModel],
) {
    if provider != Some(OPENAI_PROVIDER_ID)
        || !service.dependencies().switching.uses_key(service, account)
    {
        return;
    }
    for row in models {
        if !row
            .output_speed_levels
            .iter()
            .flatten()
            .any(|level| level.id.as_str() == FLEX)
        {
            row.unlisted_output_speed = Some(
                ProviderToken::new(FLEX.to_owned()).expect("the Flex tier ID fits the contract"),
            );
        }
    }
}

/// A turn's requested and effective defaults, with the original names for settlement.
pub(crate) struct CodexTurnSpeed {
    /// The preference the session keeps across model changes.
    pub(crate) requested: Option<String>,
    /// The default sent to Codex for this model.
    pub(crate) sent: Option<String>,
    levels: Vec<ProviderOutputSpeedLevel>,
}

/// Resolve a carried default and verify a new single-turn request against the same catalog.
/// Reads access programs alongside speed when the turn needs both.
pub(crate) async fn prepare_turn_speed(
    connection: &CodexAppServerConnection,
    record: &CodexSessionRecord,
    request: Option<String>,
    single: Option<&str>,
    need_programs: bool,
) -> Result<(CodexTurnSpeed, Option<crate::daybreak::Programs>), CodexError> {
    let model = &record.thread_settings.model;
    let requested = request.or_else(|| record.output_speed_request.clone());
    let needs_switches = needs_speed_catalog(requested.as_deref()) || needs_speed_catalog(single);
    let (mut catalog, programs) = if need_programs || needs_switches || single == Some(FLEX) {
        let provider = model_provider(
            connection.into(),
            &record.service,
            &record.provider_account_id,
            Some(&record.thread_id),
            Some(&record.thread_settings.working_directory),
        )
        .await;
        let (mut catalog, programs) =
            read_codex_turn_catalog(connection, provider.as_deref(), Some(model))
                .await
                .map_err(CodexError::Driver)?;
        if single == Some(FLEX) {
            allow_unlisted_flex(
                &record.service,
                &record.provider_account_id,
                provider.as_deref(),
                &mut catalog,
            );
        }
        (catalog, programs)
    } else {
        (Vec::new(), None)
    };
    let levels = find_codex_model_row(&catalog, model)
        .and_then(|row| row.output_speed_levels.clone())
        .unwrap_or_default();
    if needs_switches {
        filter_enabled_tiers(
            connection.into(),
            Some(record.thread_id.clone()),
            &mut catalog,
        )
        .await;
    }
    if let Some(level) = single {
        ProviderAxisInvalid::check_output_speed(
            record.lead_agent_id,
            level,
            &catalog,
            model,
            false,
            DESCRIPTOR.standard_output_speed,
        )
        .map_err(|error| CodexError::Driver(error.into()))?;
    }
    let sent = choose_speed(&catalog, model, requested.clone());
    Ok((
        CodexTurnSpeed {
            requested,
            sent,
            levels,
        },
        programs,
    ))
}

/// Native reviews inherit the thread's default. Codex retains an acknowledged change even if
/// the review itself later fails to start.
pub(crate) async fn apply_review_speed(
    record: &mut CodexSessionRecord,
    connection: &CodexAppServerConnection,
    request: Option<String>,
) -> Result<CodexTurnSpeed, CodexError> {
    let (speed, _) = prepare_turn_speed(connection, record, request, None, false).await?;
    if speed.sent.is_some() {
        crate::session::controls::update_codex_turn_defaults(
            connection,
            &record.thread_id,
            None,
            None,
            speed.sent.as_deref(),
        )
        .await?;
        record.output_speed_request.clone_from(&speed.requested);
    }
    Ok(speed)
}

/// Standard and carried flex remain available. Other tiers run at standard when absent from
/// the model's row. Fails if the required catalog read fails.
pub(crate) async fn resolve_codex_output_speed_level<CatalogRead>(
    read_catalog: impl FnOnce() -> CatalogRead,
    model: &str,
    level: Option<String>,
) -> Result<Option<String>, DriverError>
where
    CatalogRead: Future<Output = Result<Vec<ProviderModel>, DriverError>>,
{
    if !needs_speed_catalog(level.as_deref()) {
        return Ok(level);
    }
    let catalog = read_catalog().await?;
    Ok(choose_speed(&catalog, model, level))
}

/// Whether the requested tier depends on the model’s advertised choices.
pub(crate) fn needs_speed_catalog(level: Option<&str>) -> bool {
    level.is_some_and(|level| level != DESCRIPTOR.standard_output_speed && level != FLEX)
}

/// Resolves a tier from the turn’s catalog, falling back to standard for an unavailable speed.
pub(crate) fn choose_speed(
    catalog: &[ProviderModel],
    model: &str,
    level: Option<String>,
) -> Option<String> {
    if !needs_speed_catalog(level.as_deref()) {
        return level;
    }
    let level = level?;
    let is_listed = find_codex_model_row(catalog, model)
        .and_then(|row| row.output_speed_levels.as_ref())
        .is_some_and(|levels| levels.iter().any(|listed| listed.id.as_str() == level));
    Some(if is_listed {
        level
    } else {
        DESCRIPTOR.standard_output_speed.to_owned()
    })
}

/// The tier a `thread/start`, `thread/resume` or `thread/fork` reply declares; `None` when the
/// reply carries no `serviceTier` member or one the contract's bounds refuse, which is reported.
pub(crate) fn read_codex_declared_tier(
    session_id: SessionId,
    reply: &RawValue,
) -> Option<ProviderOutputSpeedState> {
    let tier = read_codex_object::<ServiceTierCarrier>(reply.get())?.service_tier?;
    read_tier(session_id, tier)
}

/// Arms an accepted turn's run to report the tier it settles at, answering the settlement now when
/// the turn already ended, on the tier the thread holds. A turn whose `sent_level` changes the
/// declared tier settles on the settings notice that change produces; any other on its first item.
pub(crate) fn arm_codex_run_output_speed(
    record: &mut CodexSessionRecord,
    turn_id: String,
    run_id: RunId,
    speed: CodexTurnSpeed,
) -> Option<CodexSettledOutputSpeed> {
    if record.is_turn_settled(&turn_id) {
        return settlement(record, run_id, speed.levels);
    }
    let awaits_settings_notice = speed.sent.as_deref().is_some_and(|sent_level| {
        record
            .declared_output_speed
            .as_ref()
            .is_none_or(|declared| declared.declared.as_str() != sent_level)
    });
    record.unsettled_output_speed_runs.insert(
        turn_id,
        CodexUnsettledOutputSpeedRun {
            run_id,
            awaits_settings_notice,
            levels: speed.levels,
        },
    );
    None
}

/// Reads one frame of the session's own conversation into the speed report: `thread/settings/
/// updated` sets the declared tier and settles every armed run; a turn's first `item/started`
/// settles its run unless it awaits that notice; its `turn/completed` settles whatever is left. A
/// helper's frames change nothing.
pub(crate) fn observe_codex_output_speed_frame(
    record: &mut CodexSessionRecord,
    method: &str,
    params: &RawValue,
) -> Vec<CodexSettledOutputSpeed> {
    let Some(frame) = read_codex_object::<SpeedFrame>(params.get()) else {
        return Vec::new();
    };
    if frame.thread_id.as_deref() != Some(record.thread_id.as_str()) {
        return Vec::new();
    }
    match method {
        THREAD_SETTINGS_UPDATED_METHOD => {
            let Some(tier) = frame
                .thread_settings
                .and_then(|settings| read_codex_object::<ServiceTierCarrier>(settings.get()))
                .and_then(|settings| settings.service_tier)
            else {
                return Vec::new();
            };
            record.declared_output_speed = read_tier(record.session_id, tier);
            let turn_ids: Vec<String> =
                record.unsettled_output_speed_runs.keys().cloned().collect();
            turn_ids
                .iter()
                .filter_map(|turn_id| settle_turn(record, turn_id))
                .collect()
        }
        ITEM_STARTED_METHOD => frame
            .turn_id
            .filter(|turn_id| {
                record
                    .unsettled_output_speed_runs
                    .get(turn_id)
                    .is_some_and(|unsettled| !unsettled.awaits_settings_notice)
            })
            .and_then(|turn_id| settle_turn(record, &turn_id))
            .into_iter()
            .collect(),
        TURN_COMPLETED_METHOD => frame
            .turn
            .and_then(|turn| turn.id)
            .and_then(|turn_id| settle_turn(record, &turn_id))
            .into_iter()
            .collect(),
        _ => Vec::new(),
    }
}

fn settle_turn(record: &mut CodexSessionRecord, turn_id: &str) -> Option<CodexSettledOutputSpeed> {
    let unsettled = record.unsettled_output_speed_runs.remove(turn_id)?;
    settlement(record, unsettled.run_id, unsettled.levels)
}

// Nothing is reported for a thread that never declared a tier.
fn settlement(
    record: &CodexSessionRecord,
    run_id: RunId,
    levels: Vec<ProviderOutputSpeedLevel>,
) -> Option<CodexSettledOutputSpeed> {
    let mut state = record.declared_output_speed.clone()?;
    state.levels = levels;
    Some(CodexSettledOutputSpeed {
        session_id: record.session_id,
        run_id,
        provider_account_id: record.provider_account_id.clone(),
        state,
    })
}

// A `null` tier is a thread on standard speed: a reading, never an absence.
fn read_tier(session_id: SessionId, tier: Option<Value>) -> Option<ProviderOutputSpeedState> {
    let mut state = read_declared_output_speed(DeclaredOutputSpeed {
        provider: DESCRIPTOR.provider_id(),
        session_id,
        declared: tier.unwrap_or_else(|| Value::from(DESCRIPTOR.standard_output_speed)),
        reason: None,
    })?;
    if state.declared.as_str() == DESCRIPTOR.standard_output_speed {
        state.effective = Some(DESCRIPTOR.output_speed_level(state.declared.clone(), None));
    }
    Some(state)
}
