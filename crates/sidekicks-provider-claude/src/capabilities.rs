//! Claude Code's capability declaration and its model catalog read: the flags the driver delivers,
//! narrowed by the zero-turn probe of the build the version reading describes, and the `models` of
//! a control-only process's `list_models` reply made into the picker's models.

use serde::Deserialize;
use serde_json::value::RawValue;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::capability::probe::{CapabilityProbeExchange, read_provider_capabilities};
use sidekicks_provider::driver::capabilities::{DriverCapabilityFlag, DriverCapabilityFlags};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::GetCapabilitiesResult;
use sidekicks_provider::driver::diagnostics::{DriverDiagnosticKind, DriverDiagnosticRecord};
use sidekicks_provider::driver::error_causes::ModelCatalogUnreadable;
use sidekicks_provider::lenient_object;
use sidekicks_provider::spawned_version::SpawnedProviderVersionReading;
use sidekicks_std::mutex_lock::lock;

use super::DESCRIPTOR;
use super::capability_probe::CAPABILITY_PROBE_RULES;
use super::session::model_figures::ClaudeModelFigures;
use super::session::permission_level::ClaudeOfferedLevels;
use super::session::transport::inbound::read_object;
use super::session::transport::readings::{ClaudeModelCatalogReading, ClaudeModelContextRead};
use super::spawn::launch::initialize_reply::{
    ClaudeModelEffort, read_claude_initialize_declaration,
};
use super::tools::claude_tool_metadata;

/// The capability contract's version, which the writer compares to see a change; it moves
/// whenever the shape of what this driver declares changes.
const CLAUDE_CAPABILITY_CONTRACT_VERSION: &str = "5.0.0";

/// The reply the catalog is read from, as Claude Code's wire names it.
const CLAUDE_CATALOG_REPLY_NAME: &str = "Claude list_models";

/// The reserved model `value` that points at whichever model is currently the default.
pub(crate) const CLAUDE_DEFAULT_MODEL_POINTER: &str = "default";

/// The suffix Claude Code puts on a model id for that model's 1M-token window.
pub(crate) const CLAUDE_LARGER_WINDOW_MARK: &str = "[1m]";

/// One catalog model text: an id, a name or an effort.
type CatalogText = FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>;

/// A `list_models` reply's catalog; every other member is left unread.
#[derive(Deserialize)]
struct ModelListReply {
    models: Vec<Box<RawValue>>,
}

/// A malformed identity or speed flag invalidates only this row.
#[derive(Deserialize)]
struct CatalogRow {
    value: Option<String>,
    #[serde(rename = "resolvedModel")]
    resolved_model: Option<String>,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    #[serde(rename = "supportsFastMode", default)]
    supports_fast_mode: Option<bool>,
    #[serde(flatten)]
    effort: ClaudeModelEffort,
}

lenient_object!(ModelListReply, CatalogRow);

/// Reads the capabilities of the build `version` describes: probes that same build through
/// `exchange`, reports each flag the probe withdrew, and composes the driver's flags, tools and
/// the version it printed. Fails with [`DriverError::CapabilityProbe`] when the probe read fails.
pub(crate) async fn read_claude_capabilities(
    version: &SpawnedProviderVersionReading,
    exchange: &mut impl CapabilityProbeExchange,
) -> Result<GetCapabilitiesResult, DriverError> {
    read_provider_capabilities(
        &DESCRIPTOR,
        &CAPABILITY_PROBE_RULES,
        &DriverCapabilityFlags::from_fn(is_claude_flag_declared),
        CLAUDE_CAPABILITY_CONTRACT_VERSION,
        claude_tool_metadata(),
        version,
        exchange,
    )
    .await
}

/// Answers the model list from one control-only process's reading, started in
/// `spawn_environment`: the catalog, each row with the context window held for its model id at
/// that environment's endpoint, the one this reading's `get_context_usage` reported among them.
/// The same declaration resolves model aliases and refreshes this account's offered levels.
/// Fails as [`normalize_claude_model_catalog`] does; no stored list stands in for the provider's.
pub(crate) fn resolve_claude_model_catalog(
    reading: ClaudeModelCatalogReading,
    figures: &ClaudeModelFigures,
    spawn_environment: &[(String, String)],
    provider_account_id: ProviderAccountId,
) -> Result<Vec<ProviderModel>, DriverError> {
    let declaration = read_claude_initialize_declaration(reading.initialize.as_deref());
    let speed_available = declaration.fast_mode.fast_mode_state.is_some();
    let context =
        ClaudeModelContextRead::from_reply(&declaration, None, reading.context_usage.as_deref());
    figures.record_levels(
        provider_account_id,
        ClaudeOfferedLevels::from_declaration(declaration, reading.sandbox),
    );
    let models = normalize_claude_model_catalog(
        reading.models.as_ref().map(|reply| reply.get()),
        speed_available,
        figures,
    )?;
    figures.record_context_reads(spawn_environment, vec![context]);
    Ok(models
        .into_iter()
        .map(|model| ProviderModel {
            context_window: figures
                .context_window_of(spawn_environment, model.id.as_str())
                .and_then(SafeInt::new),
            ..model
        })
        .collect())
}

/// Reads the `models` of one `list_models` reply's JSON text into the picker's models, in the
/// provider's order, one per resolved model, a row naming the model beating the `default` pointer;
/// the row of the model the pointer resolves to is marked default, the pointer's own row where no
/// named row lists that model. Fails if no usable models remain.
fn normalize_claude_model_catalog(
    reply: Option<&str>,
    speed_available: bool,
    figures: &ClaudeModelFigures,
) -> Result<Vec<ProviderModel>, DriverError> {
    let Some(ModelListReply { models: rows }) = reply.and_then(read_object) else {
        return Err(catalog_unreadable(
            "the reply is not an object with a `models` array",
        ));
    };
    // In the provider's order, its recommended model first; each with whether the pointer gave it.
    let mut by_resolved_model: Vec<(ProviderModel, bool)> = Vec::with_capacity(rows.len());
    // The model the first `default` pointer resolves to, its window mark as the catalog writes it.
    let mut default_model: Option<CatalogText> = None;
    for (index, row) in rows.iter().enumerate() {
        let Some((model, from_pointer)) =
            read_object(row.get()).and_then(|row| read_catalog_row(row, speed_available))
        else {
            lock(&figures.catalog_reports).report(&DriverDiagnosticRecord {
                provider: DESCRIPTOR.provider_id(),
                provider_account_id: None,
                kind: DriverDiagnosticKind::ModelCatalogMemberUnreadable,
                raw_wire_type: Some("list_models:models".to_owned()),
                disposition_reason: "Claude Code returned an unreadable model row".to_owned(),
                details: [("row".to_owned(), (index + 1).into())]
                    .into_iter()
                    .collect(),
            });
            continue;
        };
        if from_pointer && default_model.is_none() {
            default_model = Some(model.id.clone());
        }
        // Prefer the resolved id so aliases collapse without losing window variants.
        match by_resolved_model
            .iter_mut()
            .find(|(held, _)| held.id == model.id)
        {
            Some(held) if held.1 && !from_pointer => *held = (model, from_pointer),
            Some(_) => {}
            None => by_resolved_model.push((model, from_pointer)),
        }
    }
    if by_resolved_model.is_empty() {
        return Err(catalog_unreadable("the reply contains no usable models"));
    }
    Ok(by_resolved_model
        .into_iter()
        .map(|(model, _)| ProviderModel {
            is_default: default_model.as_ref() == Some(&model.id),
            ..model
        })
        .collect())
}

/// Whether a model id selects Claude Code's larger window.
pub(crate) fn has_larger_window_mark(model: &str) -> bool {
    model.ends_with(CLAUDE_LARGER_WINDOW_MARK)
}

/// `model` without the larger-window mark, the id the model is priced and attributed under.
pub(crate) fn without_larger_window_mark(model: &str) -> &str {
    model
        .strip_suffix(CLAUDE_LARGER_WINDOW_MARK)
        .unwrap_or(model)
}

/// Whether the driver delivers `flag`; a flag added to the set is a compile error here until it is
/// decided, and the probe may still withdraw one.
///
/// Each is delivered: `--resume` and `--resume-session-at`; a steer is a user message the running
/// turn reads at its next step, one not yet read taken back with `cancel_async_message`; tool
/// permission and dialog requests are answered mid-turn; `--mcp-config` servers' tools are called;
/// each tool call is paired with its result; thinking streams; the model moves mid-session; a run
/// takes `--json-schema`; resume-at with `--fork-session` rolls back and forks; `/goal` sets and
/// clears a goal; the daemon's tools reach the model; the session's helper definitions ride
/// `initialize.agents`; compaction is the provider's own command; the command list is read; and
/// `initialize` declares the accelerated-output state; `background_tasks` moves a command or a
/// helper the agent waits on to the background.
const fn is_claude_flag_declared(flag: DriverCapabilityFlag) -> bool {
    match flag {
        DriverCapabilityFlag::Resume
        | DriverCapabilityFlag::Steer
        | DriverCapabilityFlag::InteractiveRequests
        | DriverCapabilityFlag::Mcp
        | DriverCapabilityFlag::ToolCalls
        | DriverCapabilityFlag::ReasoningStream
        | DriverCapabilityFlag::ModelMutation
        | DriverCapabilityFlag::StructuredOutput
        | DriverCapabilityFlag::Rollback
        | DriverCapabilityFlag::SessionFork
        | DriverCapabilityFlag::SessionGoals
        | DriverCapabilityFlag::CallbackTools
        | DriverCapabilityFlag::Subagents
        | DriverCapabilityFlag::ContextCompaction
        | DriverCapabilityFlag::ProviderCommands
        | DriverCapabilityFlag::OutputSpeed
        | DriverCapabilityFlag::CommandBackground
        | DriverCapabilityFlag::HelperBackground => true,
    }
}

// One catalog row as a model, with whether it is the `default` pointer's row.
fn read_catalog_row(row: CatalogRow, speed_available: bool) -> Option<(ProviderModel, bool)> {
    let from_pointer = row.value.as_deref() == Some(CLAUDE_DEFAULT_MODEL_POINTER);
    let id = catalog_text(row.resolved_model.or(row.value))?;
    let name = catalog_text(row.display_name)?;
    let (effort_levels, effort_levels_incomplete) =
        row.effort.into_levels(|level| CatalogText::new(level).ok());
    let model = ProviderModel {
        // Read from the id alone, never the name, which is display text.
        larger_window: has_larger_window_mark(id.as_str()),
        id,
        name,
        capabilities: Vec::new(),
        effort_levels,
        effort_levels_incomplete,
        effort_toggle: None,
        output_speed_levels: DESCRIPTOR
            .static_output_speed_levels(speed_available && row.supports_fast_mode == Some(true))
            .map(|levels| {
                levels
                    .into_iter()
                    .map(|id| DESCRIPTOR.output_speed_level(id, None))
                    .collect()
            }),
        unlisted_output_speed: None,
        // Marked once the whole catalog is read, since the pointer may follow its named row.
        is_default: false,
        context_window: None,
    };
    Some((model, from_pointer))
}

// The non-empty text a catalog text holds; `None` for anything else.
fn catalog_text(text: Option<String>) -> Option<CatalogText> {
    text.filter(|text| !text.trim().is_empty())
        .and_then(|text| CatalogText::new(text).ok())
}

// Why the whole catalog could not be read.
fn catalog_unreadable(detail: &str) -> DriverError {
    DriverError::from(ModelCatalogUnreadable {
        provider: DESCRIPTOR.provider_id(),
        reply_name: CLAUDE_CATALOG_REPLY_NAME,
        detail: detail.to_owned(),
    })
}
