//! Each Codex model's context windows, read from the raw catalog `codex debug models` prints:
//! `model/list` carries no window, while each catalog row carries the model's default window, the
//! largest one it can be set to, the share of it Codex leaves usable and its own compaction point.
//! The windows an account's catalog gave a running build are kept, so a session's reading reuses
//! the picker's read of its account, and each read of the picker's list hands the catalog to the
//! calibration.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex};

use serde_json::{Map, Value, json};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_provider::driver::diagnostics::{
    DriverDiagnosticKind, DriverDiagnosticRecord, emit_driver_diagnostic,
};
use sidekicks_provider::driver::error_causes::ModelCatalogUnreadable;
use sidekicks_std::error_description::describe_error;
use sidekicks_std::mutex_lock::lock;

use crate::DESCRIPTOR;
use crate::calibration::CodexCompactionLimits;
use crate::service::command::catalog::{CatalogSelection, CodexCatalogOwner};
use crate::service::supervisor::CodexService;

/// The catalog dump's name, as an unreadable catalog's refusal names it.
const CODEX_CATALOG_DUMP_NAME: &str = "Codex debug models";

/// The share of a window Codex leaves usable where a catalog row names none, in percent.
pub(crate) const CODEX_DEFAULT_USABLE_PERCENT: u64 = 95;

/// The share of the whole window Codex compacts at where nothing lowers it, in percent.
pub(crate) const CODEX_DEFAULT_COMPACTION_PERCENT: u64 = 90;

/// One model's windows as Codex's catalog gives them, in tokens; either window may be absent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CodexModelWindow {
    /// The model's default window.
    pub(crate) context_window: Option<u64>,
    /// The largest window the model can be set to.
    pub(crate) max_context_window: Option<u64>,
    /// The share of the window Codex leaves usable, in percent.
    pub(crate) usable_percent: u64,
    /// The compaction point the catalog sets for the model, where it sets one.
    pub(crate) auto_compact_token_limit: Option<u64>,
}

/// Each model's windows by its slug.
pub(crate) type CodexModelWindows = HashMap<String, CodexModelWindow>;

/// One read of an account's catalog, or a home's on no account: whose catalog it is, the dump as
/// Codex printed it and each model's windows in it.
#[derive(Clone)]
pub(crate) struct CodexCatalogReading {
    /// The installation and dump that yielded these windows.
    pub(crate) digest: blake3::Hash,
    /// The dump, as `codex debug models` printed it.
    pub(crate) dump: Arc<str>,
    /// Each model's windows the dump gives.
    pub(crate) windows: Arc<CodexModelWindows>,
}

/// The windows each account's catalog, or each home's on no account, last gave, kept for the build
/// that printed them.
pub(crate) struct CodexModelWindowCache {
    /// Never held across an await.
    readings: Mutex<HashMap<CodexCatalogOwner, CachedModelWindows>>,
    compaction_limits: Arc<CodexCompactionLimits>,
}

struct CachedModelWindows {
    selection: CatalogSelection,
    catalog: CodexCatalogReading,
}

impl CachedModelWindows {
    fn matching(&self, selection: &CatalogSelection) -> Option<&CodexCatalogReading> {
        self.selection.matches(selection).then_some(&self.catalog)
    }
}

/// A catalog row left out of the windows, named by its slug when one could be read.
struct RejectedModelRow {
    slug: Option<String>,
    detail: String,
}

/// One dump read: each model's windows by slug, and the rows that could not be read.
struct ModelWindowReading {
    windows: CodexModelWindows,
    rejected_rows: Vec<RejectedModelRow>,
}

impl CodexModelWindow {
    /// The whole window a conversation runs, as Codex resolves it: `requested` within the
    /// largest, else the default, else the largest.
    pub(crate) fn whole_window(&self, requested: Option<u64>) -> Option<u64> {
        match requested {
            Some(requested) => Some(
                self.max_context_window
                    .map_or(requested, |largest| requested.min(largest)),
            ),
            None => self.context_window.or(self.max_context_window),
        }
    }

    /// The usable window Codex reports for a conversation on `requested`'s window.
    pub(crate) fn usable_window(&self, requested: Option<u64>) -> Option<u64> {
        self.whole_window(requested)
            .map(|whole| whole.saturating_mul(self.usable_percent) / 100)
    }

    /// Codex caps the configured or catalog limit at nine tenths of the whole window.
    pub(crate) fn default_compaction_limit(&self, whole: u64, configured: Option<u64>) -> u64 {
        let point = whole.saturating_mul(CODEX_DEFAULT_COMPACTION_PERCENT) / 100;
        configured
            .or(self.auto_compact_token_limit)
            .map_or(point, |limit| point.min(limit))
    }

    /// The model's largest window, only where it exceeds the default.
    pub(crate) fn larger_window(&self) -> Option<u64> {
        let (Some(context_window), Some(max_context_window)) =
            (self.context_window, self.max_context_window)
        else {
            return None;
        };
        (max_context_window > context_window).then_some(max_context_window)
    }

    /// A configured window selects the larger option only if Codex's clamp lands on it.
    pub(crate) fn configured_larger_window(&self, configured: SafeInt<1>) -> Option<SafeInt<1>> {
        let whole = self.whole_window(Some(configured.get()))?;
        (self.larger_window() == Some(whole))
            .then_some(whole)
            .and_then(SafeInt::new)
    }
}

impl CodexModelWindowCache {
    /// No windows kept yet; each read of the picker's catalog is handed to `compaction_limits` to
    /// calibrate.
    pub(crate) fn new(compaction_limits: Arc<CodexCompactionLimits>) -> Self {
        Self {
            readings: Mutex::default(),
            compaction_limits,
        }
    }

    /// Use a single snapshot to choose both the displayed window and the measurement.
    /// No catalog command runs from a synchronous session callback.
    pub(crate) fn session(
        &self,
        service: &Arc<CodexService>,
        selection: Option<&CatalogSelection>,
        model_id: &str,
        requested_window: Option<u64>,
    ) -> Option<(Arc<CodexModelWindows>, Option<u64>)> {
        let selection = selection.filter(|selection| selection.is_current(service))?;
        let readings = lock(&self.readings);
        let reading = readings.get(&selection.login.owner)?.matching(selection)?;
        let limit =
            self.compaction_limits
                .limit(service, selection, reading, model_id, requested_window);
        Some((Arc::clone(&reading.windows), limit))
    }

    fn cached_for(&self, selection: &CatalogSelection) -> Option<CodexCatalogReading> {
        lock(&self.readings)
            .get(&selection.login.owner)?
            .matching(selection)
            .cloned()
    }

    /// A draft can reuse measurements only for the same catalog that provided its windows.
    pub(crate) async fn read_measured_limit(
        &self,
        selection: Option<&CatalogSelection>,
        windows: &Arc<CodexModelWindows>,
        model_id: &str,
        requested_window: Option<u64>,
    ) -> Option<u64> {
        let selection = selection?;
        let reading = self.cached_for(selection)?;
        if !Arc::ptr_eq(&reading.windows, windows) {
            return None;
        }
        let limit = self
            .compaction_limits
            .read_known_limit(selection, &reading, model_id, requested_window)
            .await?;
        (self.cached_for(selection)?.digest == reading.digest).then_some(limit)
    }

    /// Drops the windows and the calibration's catalogs and limits kept for
    /// `provider_account_id`'s account, which was removed.
    pub(crate) fn forget_account(&self, provider_account_id: &ProviderAccountId) {
        lock(&self.readings).retain(|owner, _| !owner.belongs_to(provider_account_id));
        self.compaction_limits.forget_account(provider_account_id);
    }

    /// Refresh on a picker request. Other callers can reuse a verified reading. A missing
    /// selection or an unreadable dump leaves Codex's own model list intact.
    pub(crate) async fn read(
        &self,
        service: &Arc<CodexService>,
        selection: Option<&CatalogSelection>,
        offered: Option<&[ProviderModel]>,
    ) -> Arc<CodexModelWindows> {
        let Some(selection) = selection.filter(|selected| selected.is_current(service)) else {
            return Arc::default();
        };
        if offered.is_none()
            && let Some(cached) = self.cached_for(selection)
        {
            return cached.windows;
        }
        let dump = selection.read(service).await;
        let windows = Arc::new(read_codex_service_model_windows(
            dump.as_deref()
                .map_err(|error| error as &(dyn Error + 'static)),
            service,
        ));
        if !selection.is_current(service) {
            return Arc::default();
        }
        let Ok(dump) = dump else {
            return windows;
        };
        if selection.provider_version.is_none() {
            return windows;
        }
        let digest = selection.digest(&dump);
        let mut readings = lock(&self.readings);
        if !selection.is_current(service) {
            return Arc::default();
        }
        let catalog = CodexCatalogReading {
            digest,
            dump: Arc::from(dump),
            windows: Arc::clone(&windows),
        };
        self.compaction_limits
            .calibrate_catalog(service, selection, &catalog, offered);
        if windows.is_empty() {
            readings.remove(&selection.login.owner);
        } else {
            readings.insert(
                selection.login.owner.clone(),
                CachedModelWindows {
                    selection: selection.clone(),
                    catalog,
                },
            );
        }
        windows
    }
}

/// Each model's windows from the service's own catalog dump, as `codex debug models` printed it
/// or failed to. Never fails: a failed read, or a row that could not be read, is reported as
/// `modelWindowReadFailed` and leaves those models without a window.
fn read_codex_service_model_windows(
    dump: Result<&str, &(dyn Error + 'static)>,
    service: &CodexService,
) -> CodexModelWindows {
    let reading = match dump {
        Ok(dump) => read_model_windows(dump).map_err(|error| describe_error(&error)),
        Err(error) => Err(describe_error(error)),
    };
    let reading = match reading {
        Ok(reading) => reading,
        Err(detail) => {
            report_window_read_failed(service, &detail, None);
            return HashMap::new();
        }
    };
    for rejected in &reading.rejected_rows {
        report_window_read_failed(service, &rejected.detail, rejected.slug.as_deref());
    }
    reading.windows
}

/// The `model/list` rows with their window set where the catalog gives the row's slug one: the
/// default window, else the largest, as Codex resolves it. A model whose largest window exceeds
/// its default gets a second row right after it, the same id with `larger_window` set and the
/// largest window. Other rows are returned unchanged.
pub(crate) fn join_codex_model_windows(
    models: Vec<ProviderModel>,
    windows: &CodexModelWindows,
) -> Vec<ProviderModel> {
    models
        .into_iter()
        .flat_map(|model| {
            let window = windows.get(model.native_id().as_str());
            let context_window = window
                .and_then(|window| window.whole_window(None))
                .and_then(SafeInt::new);
            let Some(context_window) = context_window else {
                return vec![model];
            };
            let larger_window = window
                .and_then(CodexModelWindow::larger_window)
                .and_then(SafeInt::new);
            let default_row = ProviderModel {
                context_window: Some(context_window),
                ..model
            };
            match larger_window {
                Some(larger_window) => {
                    let larger_row = ProviderModel {
                        context_window: Some(larger_window),
                        larger_window: true,
                        // The catalog's default mark stays on the model's default-window row.
                        is_default: false,
                        ..default_row.clone()
                    };
                    vec![default_row, larger_row]
                }
                None => vec![default_row],
            }
        })
        .collect()
}

// Reads the dump row by row: a row that fails is left out among the rejected rows, and a row with
// neither window is left out. Fails when the dump is not JSON or has no `models` array.
fn read_model_windows(dump: &str) -> Result<ModelWindowReading, ModelCatalogUnreadable> {
    let rows = read_catalog_models(dump)?;
    let mut reading = ModelWindowReading {
        windows: HashMap::new(),
        rejected_rows: Vec::new(),
    };
    for row in &rows {
        match read_model_row(row) {
            Ok((slug, window)) => {
                if window.context_window.is_some() || window.max_context_window.is_some() {
                    reading.windows.insert(slug, window);
                }
            }
            Err(detail) => reading.rejected_rows.push(RejectedModelRow {
                slug: row
                    .get("slug")
                    .and_then(Value::as_str)
                    .filter(|slug| !slug.is_empty())
                    .map(str::to_owned),
                detail,
            }),
        }
    }
    Ok(reading)
}

/// The catalog rows, including models without reported window sizes.
pub(crate) fn read_catalog_models(dump: &str) -> Result<Vec<Value>, ModelCatalogUnreadable> {
    let mut parsed: Value = serde_json::from_str(dump).map_err(|error| {
        catalog_unreadable(&format!(
            "the output is not JSON ({})",
            describe_error(&error)
        ))
    })?;
    parsed
        .get_mut("models")
        .and_then(Value::as_array_mut)
        .map(std::mem::take)
        .ok_or_else(|| catalog_unreadable("the output has no `models` array"))
}

// A row's slug and windows, its usable share defaulting as Codex defaults it; a row's other
// members (its instructions, tiers and effort levels) are not read here.
fn read_model_row(row: &Value) -> Result<(String, CodexModelWindow), String> {
    let Some(row) = row.as_object() else {
        return Err("the row is not an object".to_owned());
    };
    let slug = row
        .get("slug")
        .and_then(Value::as_str)
        .filter(|slug| !slug.is_empty())
        .ok_or_else(|| "the row has no `slug` text".to_owned())?;
    Ok((
        slug.to_owned(),
        CodexModelWindow {
            context_window: read_window(row, "context_window")?,
            max_context_window: read_window(row, "max_context_window")?,
            usable_percent: read_usable_percent(row)?,
            auto_compact_token_limit: read_window(row, "auto_compact_token_limit")?,
        },
    ))
}

// A token count member: absent, or a positive whole number of tokens.
fn read_window(row: &Map<String, Value>, member: &str) -> Result<Option<u64>, String> {
    match row.get(member) {
        None => Ok(None),
        Some(window) => window
            .as_u64()
            .filter(|tokens| *tokens > 0)
            .map(Some)
            .ok_or_else(|| format!("`{member}` is not a positive whole number")),
    }
}

// The row's usable share: absent for the default, else a whole percent from 1 to 100.
fn read_usable_percent(row: &Map<String, Value>) -> Result<u64, String> {
    match row.get("effective_context_window_percent") {
        None => Ok(CODEX_DEFAULT_USABLE_PERCENT),
        Some(percent) => percent
            .as_u64()
            .filter(|percent| (1..=100).contains(percent))
            .ok_or_else(|| {
                "`effective_context_window_percent` is not a whole percent from 1 to 100".to_owned()
            }),
    }
}

fn catalog_unreadable(detail: &str) -> ModelCatalogUnreadable {
    ModelCatalogUnreadable {
        provider: DESCRIPTOR.provider_id(),
        reply_name: CODEX_CATALOG_DUMP_NAME,
        detail: detail.to_owned(),
    }
}

// Reports a catalog that could not be read, naming the account whose home it is and never the
// home's path.
fn report_window_read_failed(service: &CodexService, detail: &str, slug: Option<&str>) {
    let mut details = Map::new();
    if let Some(slug) = slug {
        details.insert("slug".to_owned(), json!(slug));
    }
    emit_driver_diagnostic(&DriverDiagnosticRecord {
        provider: DESCRIPTOR.provider_id(),
        provider_account_id: service.provider_account_id(),
        kind: DriverDiagnosticKind::ModelWindowReadFailed,
        raw_wire_type: None,
        disposition_reason: detail.to_owned(),
        details,
    });
}
