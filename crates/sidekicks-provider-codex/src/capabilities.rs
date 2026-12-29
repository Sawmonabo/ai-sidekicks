//! Codex's capability declaration and its model catalog read: the flags the driver delivers,
//! narrowed by the zero-turn probe of the build the version reading describes, and the
//! `model/list` pages driven to their end into the picker's models.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;
use serde_json::{Map, Value};
use sidekicks_contracts::provider::driver::capabilities::{
    ProviderEffortToggle, ProviderModel, find_provider_model_row,
};
use sidekicks_contracts::provider::driver::methods::PROVIDER_WIRE_TOKEN_MAX_LEN;
use sidekicks_contracts::provider::driver::output_speed::{
    OutputSpeedKind, ProviderOutputSpeedLevel,
};
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_provider::capability::probe::{CapabilityProbeExchange, read_provider_capabilities};
use sidekicks_provider::driver::capabilities::{DriverCapabilityFlag, DriverCapabilityFlags};
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::params_and_results::GetCapabilitiesResult;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, OnceReportedDiagnostics,
};
use sidekicks_provider::driver::error_causes::ModelCatalogUnreadable;
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::record_readers::read_non_empty_string;
use sidekicks_provider::spawned_version::SpawnedProviderVersionReading;

use super::DESCRIPTOR;
use super::capability_probe::CAPABILITY_PROBE_RULES;
use super::output_speed::{FLEX, ULTRAFAST};
use super::tools::codex_tool_metadata;
use super::transport::connection::{CodexPageCursors, CodexRequests};
use crate::app_server_protocol::{MODEL_LIST_METHOD, ModelListParams};
use crate::config_read::OPENAI_PROVIDER_ID;

/// The capability contract's version, which the writer compares to see a change; it moves
/// whenever the shape of what this driver declares changes.
const CODEX_CAPABILITY_CONTRACT_VERSION: &str = "4.0.0";

/// The most pages a catalog read takes: Codex answers its whole catalog on one page when no page
/// size is asked, so a service still sending cursors past this is faulty.
const CODEX_MODEL_CATALOG_MAX_PAGES: usize = 20;

/// The most rows a catalog read keeps across its pages.
const CODEX_MODEL_CATALOG_MAX_ROWS: usize = 1000;

/// Codex names its lower-credit suggestion in the client, separately from automatic fallback.
pub(crate) const LOWER_CREDIT_MODEL: &str = "gpt-6-luna";

/// The Reserve model has its own eligibility rules for model changes.
pub(crate) const RESERVE_MODEL: &str = "gpt-reserve";

/// One catalog model text: an id, a name, a tier id or an effort.
type CatalogText = FreeFormText<PROVIDER_WIRE_TOKEN_MAX_LEN>;

/// One `model/list` result: its rows and the cursor of the next page, `null` on the last.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModelListPage {
    #[serde(default)]
    data: Option<Value>,
    #[serde(default)]
    next_cursor: Option<String>,
}

// Where a row sits in the catalog, for the words of a fault or a report.
#[derive(Clone, Copy)]
struct RowPlace {
    page: usize,
    row: usize,
}

// Catalog details stay with the picker row, even when a later row's slug equals its id.
struct ModelDetails {
    default_effort: Option<CatalogText>,
    visible: bool,
    programs: Option<crate::daybreak::Programs>,
}

/// The models, ids and cursors read across `model/list` pages, bounded by the read's limits.
struct CodexModelCatalogReader {
    provider: ProviderId,
    models: Vec<ProviderModel>,
    details: HashMap<String, ModelDetails>,
    has_daybreak: bool,
    lacks_program_evidence: bool,
    seen_cursors: CodexPageCursors,
    pages_read: usize,
    rows_read: usize,
}

/// Reads the capabilities of the build `version` describes: probes that same build through
/// `exchange`, reports each flag the probe withdrew, and composes the driver's flags, tools and
/// the version it printed. Fails with [`DriverError::CapabilityProbe`] when the probe read fails.
pub(crate) async fn read_codex_capabilities(
    version: &SpawnedProviderVersionReading,
    exchange: &mut impl CapabilityProbeExchange,
) -> Result<GetCapabilitiesResult, DriverError> {
    read_provider_capabilities(
        &DESCRIPTOR,
        &CAPABILITY_PROBE_RULES,
        &DriverCapabilityFlags::from_fn(is_codex_flag_declared),
        CODEX_CAPABILITY_CONTRACT_VERSION,
        codex_tool_metadata(),
        version,
        exchange,
    )
    .await
}

/// Resolve a carried choice from the loaded provider on this connection. A cold thread
/// still uses the service defaults until Codex reports the provider it actually loaded.
pub(crate) async fn read_codex_service_model_catalog<'a>(
    connection: impl Into<CodexRequests<'a>>,
    loaded: Option<(&crate::service::supervisor::CodexService, &str)>,
) -> Result<Vec<ProviderModel>, DriverError> {
    let connection = connection.into();
    let provider = loaded.and_then(|(service, id)| service.thread_model_provider(id));
    let thread_id = loaded
        .filter(|_| provider.is_some())
        .map(|(_, id)| id.to_owned());
    let mut models = read_catalog(connection, provider.as_deref(), false)
        .await?
        .models;
    crate::output_speed::filter_enabled_tiers(connection, thread_id, &mut models).await;
    Ok(models)
}

/// The picker reads settings on the same account and, when live here, the same conversation.
/// A failed speed read leaves the model itself available.
pub(crate) async fn read_codex_model_choices(
    connection: CodexRequests<'_>,
    service: &crate::service::supervisor::CodexService,
    account: &sidekicks_contracts::provider::account::record::ProviderAccountId,
    thread_id: Option<String>,
    folder: Option<&std::path::Path>,
) -> Result<Vec<ProviderModel>, DriverError> {
    let provider = crate::output_speed::model_provider(
        connection,
        service,
        account,
        thread_id.as_deref(),
        folder,
    )
    .await;
    let mut models = read_catalog(connection, provider.as_deref(), false)
        .await?
        .models;
    crate::output_speed::allow_unlisted_flex(service, account, provider.as_deref(), &mut models);
    crate::output_speed::filter_enabled_tiers(connection, thread_id, &mut models).await;
    Ok(models)
}

/// The lead selection and the evidence obtained while resolving it.
pub(crate) struct CodexLeadModel {
    /// The requested, personal or default model.
    pub(crate) id: CatalogText,
    /// The personal or model default effort.
    pub(crate) effort: Option<CatalogText>,
    /// Whether the selected model appeared when this read needed a catalog.
    pub(crate) listed: Option<bool>,
}

/// The selected model and its default effort, using the catalog's default row only where no
/// model was selected. Fails on an unreadable catalog or a missing default when one is needed.
pub(crate) async fn read_codex_lead_model(
    connection: CodexRequests<'_>,
    selected: Option<CatalogText>,
    effort: Option<CatalogText>,
) -> Result<CodexLeadModel, DriverError> {
    if let (Some(model), Some(effort)) = (&selected, &effort) {
        return Ok(CodexLeadModel {
            id: model.clone(),
            effort: Some(effort.clone()),
            listed: None,
        });
    }
    let catalog = read_catalog(connection, None, false).await?;
    let row = match selected.as_ref() {
        Some(model) => find_codex_model_row(&catalog.models, model.as_str()),
        None => catalog.models.iter().find(|row| row.is_default),
    };
    let model = row
        .map(|row| row.native_id().clone())
        .or(selected)
        .ok_or_else(|| catalog.unreadable("the catalog names no default model"))?;
    let effort = effort.or_else(|| {
        catalog
            .details
            .get(row?.id.as_str())?
            .default_effort
            .clone()
    });
    Ok(CodexLeadModel {
        listed: Some(row.is_some()),
        id: model,
        effort,
    })
}

/// Reads the selected model’s access programs and speed choices in one catalog traversal.
pub(crate) async fn read_codex_turn_catalog<'a>(
    connection: impl Into<CodexRequests<'a>>,
    provider: Option<&str>,
    model: Option<&str>,
) -> Result<(Vec<ProviderModel>, Option<crate::daybreak::Programs>), DriverError> {
    if model.is_some_and(|name| CatalogText::new(name.to_owned()).is_err()) {
        return Ok((Vec::new(), None));
    }
    let mut read = read_catalog(connection.into(), provider, model.is_some()).await?;
    let programs = model.and_then(|name| {
        let row = find_routing_model(&read.models, name)?;
        read.details.get_mut(row.id.as_str())?.programs.take()
    });
    Ok((read.models, programs))
}

/// Command availability is account-wide. Only a complete catalog with explicit
/// programs on every model can confirm that none offer Daybreak.
pub(crate) async fn read_daybreak_availability(
    connection: CodexRequests<'_>,
    provider: &str,
) -> Result<Option<bool>, DriverError> {
    let read = read_catalog(connection, Some(provider), true).await?;
    if read.has_daybreak {
        return Ok(Some(true));
    }
    Ok((!read.models.is_empty() && !read.lacks_program_evidence).then_some(false))
}

/// Resolve provider-ordered slugs on one bounded catalog read. A hidden model requires
/// a Reserve instruction. The picker id may be an alias for the routing slug.
pub(crate) async fn read_usage_model(
    connection: CodexRequests<'_>,
    candidates: &[&str],
    reserve: bool,
    effort: Option<&str>,
) -> Result<Option<(ProviderModel, CatalogText)>, DriverError> {
    let catalog = read_catalog(connection, Some(OPENAI_PROVIDER_ID), reserve).await?;
    for &candidate in candidates {
        let Some(row) = find_routing_model(&catalog.models, candidate) else {
            continue;
        };
        let Some(details) = catalog.details.get(row.id.as_str()) else {
            continue;
        };
        let Some(default) = &details.default_effort else {
            continue;
        };
        if !(details.visible || (reserve && candidate == RESERVE_MODEL)) {
            continue;
        }
        let effort = row
            .effort_levels
            .as_deref()
            .unwrap_or_default()
            .iter()
            .find(|level| Some(level.as_str()) == effort)
            .unwrap_or(default);
        return Ok(Some((row.clone(), effort.clone())));
    }
    Ok(None)
}

/// A live Reserve route borrows presentation and effort settings from its ordinary
/// model. Keep the route, and never expose it as the default for a new conversation.
pub(crate) fn reserve_choices(
    service: &crate::service::supervisor::CodexService,
    models: &mut Vec<ProviderModel>,
) -> Result<(), DriverError> {
    let reading = service.rate_limit_reading().observation;
    let mut reserve = reading
        .normal_model(RESERVE_MODEL)
        .and_then(|slug| find_routing_model(models, slug))
        .or_else(|| find_routing_model(models, LOWER_CREDIT_MODEL))
        .cloned()
        .ok_or_else(|| {
            DriverError::from(ModelCatalogUnreadable {
                provider: DESCRIPTOR.provider_id(),
                reply_name: MODEL_LIST_METHOD,
                detail: "Luna model settings are unavailable. Try again in a moment.".to_owned(),
            })
        })?;
    reserve.id = CatalogText::new(RESERVE_MODEL.to_owned()).expect("the native slug fits");
    reserve.is_default = false;
    // A temporary route borrows only display and effort choices.
    reserve.review_on_selection = None;
    reserve.yolo_note = None;
    if let Some(toggle) = &mut reserve.effort_toggle {
        toggle.model = reserve.id.clone();
        toggle.can_enable = false;
        toggle.requires_ordinary_usage = !reading.recovered();
    }
    if reading.recovered() {
        models.retain(|row| row.id != reserve.id && row.native_id() != &reserve.id);
    } else {
        models.clear();
    }
    models.push(reserve);
    Ok(())
}

async fn read_catalog(
    connection: CodexRequests<'_>,
    provider: Option<&str>,
    include_hidden: bool,
) -> Result<CodexModelCatalogReader, DriverError> {
    let mut reader = CodexModelCatalogReader::default();
    let mut diagnostics = OnceReportedDiagnostics::default();
    let mut cursor = None;
    loop {
        let reply = connection
            .request(
                MODEL_LIST_METHOD,
                &ModelListParams {
                    cursor,
                    include_hidden: include_hidden.then_some(true),
                    limit: None,
                    model_provider: provider.map(str::to_owned),
                },
            )
            .await?;
        cursor = reader.read_page(reply.get(), &mut diagnostics)?;
        if cursor.is_none() {
            return Ok(reader);
        }
    }
}

/// `model`'s row in a Codex catalog, `None` for a model it does not list. `model/list` lists each
/// model once, on its default row, and its effort levels and tiers hold on either window.
pub(crate) fn find_codex_model_row<'catalog>(
    catalog: &'catalog [ProviderModel],
    model: &str,
) -> Option<&'catalog ProviderModel> {
    find_provider_model_row(catalog, model, false)
}

// Access programs and usage routes require an explicit provider slug. A picker
// alias alone cannot establish eligibility for a request to that model.
fn find_routing_model<'a>(catalog: &'a [ProviderModel], slug: &str) -> Option<&'a ProviderModel> {
    find_codex_model_row(catalog, slug).filter(|row| {
        row.effort_toggle
            .as_ref()
            .is_some_and(|toggle| toggle.model.as_str() == slug)
    })
}

impl CodexModelCatalogReader {
    /// Keeps readable rows up to the first repeated cursor or read limit. Fails only if the
    /// page itself is unreadable or missing its data array.
    fn read_page(
        &mut self,
        reply: &str,
        diagnostics: &mut OnceReportedDiagnostics,
    ) -> Result<Option<String>, DriverError> {
        let page = self.pages_read + 1;
        let text = decode_inbound_json(reply.as_bytes());
        let ModelListPage { data, next_cursor } = serde_json::from_str(&text).map_err(|error| {
            self.unreadable(&format!("page {page} is not a readable reply: {error}"))
        })?;
        let Some(Value::Array(rows)) = data else {
            return Err(self.unreadable(&format!("page {page} has no `data` array")));
        };
        for (index, row) in rows.iter().enumerate() {
            let place = RowPlace {
                page,
                row: index + 1,
            };
            if self.rows_read == CODEX_MODEL_CATALOG_MAX_ROWS {
                self.lacks_program_evidence = true;
                self.report_catalog_fault(
                    diagnostics,
                    "data",
                    place,
                    None,
                    "the catalog reached the row limit, keeping the rows already read",
                );
                return Ok(None);
            }
            self.rows_read += 1;
            if let Err(reason) = self.read_row(row, place, diagnostics) {
                self.lacks_program_evidence = true;
                self.report_catalog_fault(diagnostics, "data[]", place, None, reason);
            }
        }
        self.pages_read = page;
        let place = RowPlace {
            page,
            row: rows.len(),
        };
        match self.seen_cursors.next(MODEL_LIST_METHOD, next_cursor) {
            Ok(None) => Ok(None),
            Ok(Some(cursor)) if page < CODEX_MODEL_CATALOG_MAX_PAGES => Ok(Some(cursor)),
            Ok(Some(_)) => {
                self.lacks_program_evidence = true;
                self.report_catalog_fault(
                    diagnostics,
                    "nextCursor",
                    place,
                    None,
                    "the catalog reached the page limit, keeping the rows already read",
                );
                Ok(None)
            }
            Err(_) => {
                self.lacks_program_evidence = true;
                self.report_catalog_fault(
                    diagnostics,
                    "nextCursor",
                    place,
                    None,
                    "the catalog repeated a cursor, keeping the rows already read",
                );
                Ok(None)
            }
        }
    }

    fn read_row(
        &mut self,
        row: &Value,
        place: RowPlace,
        diagnostics: &mut OnceReportedDiagnostics,
    ) -> Result<(), &'static str> {
        let row = row
            .as_object()
            .ok_or("skipping a row that is not an object")?;
        let id =
            read_catalog_text(row, "id").ok_or("skipping a row with an unreadable model id")?;
        let name = read_catalog_text(row, "displayName")
            .ok_or("skipping a row with an unreadable display name")?;
        if self.details.contains_key(id.as_str()) {
            return Err("skipping a duplicate model id");
        }
        let output_speed_levels = self.read_service_tiers(row, &id, place, diagnostics);
        let (effort_levels, effort_levels_incomplete) =
            self.read_effort_levels(row, &id, place, diagnostics);
        let default_effort = read_catalog_text(row, "defaultReasoningEffort");
        let model = read_catalog_text(row, "model");
        let visible = row.get("hidden") == Some(&Value::Bool(false));
        let is_default = row.get("isDefault") == Some(&Value::Bool(true));
        let programs = crate::daybreak::Programs::read(row);
        self.has_daybreak |= programs
            .as_ref()
            .is_some_and(crate::daybreak::Programs::offers_daybreak);
        self.lacks_program_evidence |= programs.is_none();
        self.details.insert(
            id.as_str().to_owned(),
            ModelDetails {
                default_effort: default_effort.clone(),
                visible,
                programs,
            },
        );
        let cyber =
            model.is_some() && row.get("modelSpecialty").and_then(Value::as_str) == Some("cyber");
        let effort_toggle = model.map(|model| {
            persistent_toggle(
                model,
                visible,
                effort_levels.as_deref().unwrap_or_default(),
                default_effort,
            )
        });
        self.models.push(ProviderModel {
            review_on_selection: cyber.then(|| {
                FreeFormText::new(
                    r#"Cyber models default to "Approve for me" for safety reasons."#.to_owned(),
                )
                .expect("the provider's warning fits")
            }),
            yolo_note: cyber.then(|| {
                FreeFormText::new(
                    "Cyber models carry a higher risk of dangerous actions.".to_owned(),
                )
                .expect("the provider's caution fits")
            }),
            id,
            name,
            capabilities: Vec::new(),
            effort_levels,
            effort_levels_incomplete,
            effort_toggle,
            output_speed_levels: Some(output_speed_levels),
            unlisted_output_speed: None,
            // A larger window is read from the catalog dump, which adds its own row for it.
            larger_window: false,
            is_default,
            context_window: None,
        });
        Ok(())
    }

    // Keep the provider's order. The canonical ID wins over a display alias, and a legacy
    // marker supplies Fast only in the absence of a modern tier list.
    fn read_service_tiers(
        &self,
        row: &Map<String, Value>,
        id: &CatalogText,
        place: RowPlace,
        diagnostics: &mut OnceReportedDiagnostics,
    ) -> Vec<ProviderOutputSpeedLevel> {
        let fixed = |id: &str| {
            DESCRIPTOR.output_speed_level(
                CatalogText::new(id.to_owned()).expect("a built-in tier ID fits the contract"),
                None,
            )
        };
        let mut levels = vec![fixed(DESCRIPTOR.standard_output_speed)];
        let tiers: &[Value] = match row.get("serviceTiers") {
            None | Some(Value::Null) => &[],
            Some(Value::Array(tiers)) => tiers,
            Some(_) => {
                // A malformed list still permits a reset, but cannot justify legacy Fast.
                self.report_unreadable_member(diagnostics, "serviceTiers", id, place);
                return levels;
            }
        };
        let mut seen = HashSet::new();
        for tier in tiers {
            let Some(tier) = tier.as_object() else {
                self.report_unreadable_member(diagnostics, "serviceTiers[]", id, place);
                continue;
            };
            let Some(tier_id) = read_catalog_text(tier, "id") else {
                self.report_unreadable_member(diagnostics, "serviceTiers[].id", id, place);
                continue;
            };
            if tier_id.as_str() == DESCRIPTOR.standard_output_speed || !seen.insert(tier_id.clone())
            {
                continue;
            }
            let name = read_catalog_text(tier, "name");
            if name.is_none() {
                self.report_unreadable_member(diagnostics, "serviceTiers[].name", id, place);
            }
            levels.push(DESCRIPTOR.output_speed_level(tier_id, name));
        }
        if tiers.is_empty() {
            match row.get("additionalSpeedTiers") {
                Some(Value::Array(markers)) if markers.iter().any(|marker| marker == "fast") => {
                    levels.push(fixed(
                        DESCRIPTOR.fast_output_speed.expect("Codex defines Fast"),
                    ));
                }
                Some(Value::Array(_) | Value::Null) | None => {}
                Some(_) => {
                    self.report_unreadable_member(diagnostics, "additionalSpeedTiers", id, place);
                }
            }
        } else if !levels
            .iter()
            .any(|level| level.kind == OutputSpeedKind::Fast)
            && let Some(fast) = levels.iter_mut().find(|level| {
                level.kind == OutputSpeedKind::Other
                    && !matches!(level.id.as_str(), FLEX | ULTRAFAST)
                    && level.name.as_str().eq_ignore_ascii_case("fast")
            })
        {
            fast.kind = OutputSpeedKind::Fast;
        }
        levels
    }

    // The row's reasoning efforts, each `{ reasoningEffort, description }`, kept as the open words
    // the model publishes. An unreadable list or no readable effort reads as absent, and an
    // unreadable effort is left out, each reported.
    fn read_effort_levels(
        &self,
        row: &Map<String, Value>,
        id: &CatalogText,
        place: RowPlace,
        diagnostics: &mut OnceReportedDiagnostics,
    ) -> (Option<Vec<CatalogText>>, bool) {
        let Some(Value::Array(efforts)) = row.get("supportedReasoningEfforts") else {
            self.report_unreadable_member(diagnostics, "supportedReasoningEfforts", id, place);
            return (None, true);
        };
        let mut levels = Vec::with_capacity(efforts.len());
        for effort in efforts {
            match effort
                .as_object()
                .and_then(|effort| read_catalog_text(effort, "reasoningEffort"))
            {
                Some(level) => levels.push(level),
                None => self.report_unreadable_member(
                    diagnostics,
                    "supportedReasoningEfforts[]",
                    id,
                    place,
                ),
            }
        }
        let incomplete = levels.len() != efforts.len();
        ((!levels.is_empty()).then_some(levels), incomplete)
    }

    // Reports, once per member on this connection, a row member read as absent.
    fn report_unreadable_member(
        &self,
        diagnostics: &mut OnceReportedDiagnostics,
        member: &str,
        id: &CatalogText,
        place: RowPlace,
    ) {
        self.report_catalog_fault(
            diagnostics,
            member,
            place,
            Some(id),
            "the model keeps its other settings, skipping the unreadable member",
        );
    }

    fn report_catalog_fault(
        &self,
        diagnostics: &mut OnceReportedDiagnostics,
        member: &str,
        place: RowPlace,
        id: Option<&CatalogText>,
        reason: &str,
    ) {
        let mut details = Map::from_iter([
            ("page".to_owned(), Value::from(place.page)),
            ("row".to_owned(), Value::from(place.row)),
        ]);
        if let Some(id) = id {
            details.insert("modelId".to_owned(), Value::from(id.as_str()));
        }
        diagnostics.report(&DriverDiagnosticRecord {
            provider: self.provider.clone(),
            provider_account_id: None,
            kind: DriverDiagnosticKind::ModelCatalogMemberUnreadable,
            raw_wire_type: Some(format!("{MODEL_LIST_METHOD}:{member}")),
            disposition_reason: reason.to_owned(),
            details,
        });
    }

    fn unreadable(&self, detail: &str) -> DriverError {
        DriverError::from(ModelCatalogUnreadable {
            provider: self.provider.clone(),
            reply_name: MODEL_LIST_METHOD,
            detail: detail.to_owned(),
        })
    }
}

impl Default for CodexModelCatalogReader {
    fn default() -> Self {
        Self {
            provider: DESCRIPTOR.provider_id(),
            models: Vec::new(),
            details: HashMap::new(),
            has_daybreak: false,
            lacks_program_evidence: false,
            seen_cursors: CodexPageCursors::default(),
            pages_read: 0,
            rows_read: 0,
        }
    }
}

/// Whether the driver delivers `flag` at its own boundary; a flag added to the set is a compile
/// error here until it is decided.
///
/// Each is delivered: resuming is a thread operation of its own; steering is `turn/steer`; typed
/// requests are answered mid-turn; tool servers' tools are called, though not every server's can
/// be listed; each tool call is a discrete item paired with its result; model and effort ride each
/// turn's start; a turn takes a caller's output schema; a fork at an inclusive turn boundary rolls
/// back, a build refusing the boundary failing the fork; the session moves onto a conversation
/// forked from its own; a thread keeps a goal it sets and clears; the daemon's tools reach the
/// model through the session's tool-server entry; peer agents are spawned, messaged and closed
/// within a turn; an asked compaction announces itself as an unasked one does; the skill list is
/// read and announces its changes; the service tier rides each thread and turn, which declare it
/// back, each model's tiers read from the catalog; a helper is moved to the background by a steer
/// that wakes its lead's wait. Reasoning summaries arrive as deltas. A command keeps running past
/// an interrupt, but the transport cannot move it to the background.
const fn is_codex_flag_declared(flag: DriverCapabilityFlag) -> bool {
    match flag {
        DriverCapabilityFlag::Resume
        | DriverCapabilityFlag::Steer
        | DriverCapabilityFlag::InteractiveRequests
        | DriverCapabilityFlag::Mcp
        | DriverCapabilityFlag::ToolCalls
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
        | DriverCapabilityFlag::HelperBackground
        | DriverCapabilityFlag::ReasoningStream => true,
        DriverCapabilityFlag::CommandBackground => false,
    }
}

// Codex's local app-server supports Persistent as a session effort. The native
// command can turn it off even after a catalog change withdrew the offer.
fn persistent_toggle(
    model: CatalogText,
    visible: bool,
    levels: &[CatalogText],
    default: Option<CatalogText>,
) -> ProviderEffortToggle {
    let level = CatalogText::new("persistent".to_owned()).expect("the native effort fits");
    let reserve = model.as_str() == RESERVE_MODEL;
    let fallback = default
        .filter(|value| value != &level)
        .or_else(|| levels.iter().find(|value| *value != &level).cloned());
    ProviderEffortToggle {
        model,
        can_enable: visible && !reserve && levels.contains(&level),
        requires_ordinary_usage: reserve,
        level,
        fallback,
    }
}

// The non-empty string at `key` that a catalog text holds; `None` for anything else.
fn read_catalog_text(source: &Map<String, Value>, key: &str) -> Option<CatalogText> {
    read_non_empty_string(source, key).and_then(|text| CatalogText::new(text.to_owned()).ok())
}
