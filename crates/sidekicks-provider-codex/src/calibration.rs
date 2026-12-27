//! Settle compaction limits against the exact catalog shared with the model picker and session.
//! Each effective window is measured at most once per reading. A new catalog retires previous
//! claims before admitting measurements, including those for custom windows.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_provider::installation::CommandTarget;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use tokio_util::task::TaskTracker;

use crate::calibration::measurement::{
    CodexCalibrationError, CodexCalibrationRequest, compose_codex_calibration_catalog,
    measure_codex_compaction_limit,
};
use crate::calibration::store::{CodexMeasuredWindow, read_stored_codex_limit, store_codex_limit};
use crate::model_windows::CodexCatalogReading;
use crate::service::command::catalog::{CatalogSelection, CodexCatalogOwner};
use crate::service::supervisor::CodexService;

mod log_reading;
pub(crate) mod measurement;
mod process;
mod stand_in;
pub(crate) use stand_in::serve_endpoint;
pub(crate) mod store;

/// One catalog's key in memory: the Codex build that printed it and whose catalog it is, so two
/// accounts on one build keep their own.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CodexCatalogKey {
    provider_version: String,
    owner: CodexCatalogOwner,
    target: Arc<CommandTarget>,
    digest: blake3::Hash,
}

impl CodexCatalogKey {
    fn of(selection: &CatalogSelection, digest: blake3::Hash) -> Option<Self> {
        Some(Self {
            provider_version: selection.provider_version.clone()?,
            owner: selection.login.owner.clone(),
            target: Arc::clone(&selection.target),
            digest,
        })
    }
}

/// The effective window, including the catalog cap on a custom setting.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CodexLimitKey {
    catalog: CodexCatalogKey,
    request: CodexCalibrationRequest,
}

/// Where one limit stands.
enum CodexLimitState {
    /// Read or measured now, by the one settle the key runs at a time.
    Pending(Arc<CatalogSelection>),
    Known(u64),
    Unknown,
}

/// The Codex compaction limits of one driver, shared by every session.
pub(crate) struct CodexCompactionLimits {
    reads: Arc<DatabaseReadPool>,
    writer: Arc<PortRegistration<Arc<DatabaseWriter>>>,
    tasks: TaskTracker,
    limits: Mutex<HashMap<CodexLimitKey, CodexLimitState>>,
    // Recover abandoned native runs once. A guest sweeps only on active calibration.
    sweep: tokio::sync::OnceCell<()>,
    // Serialize calibration requests through scratch cleanup.
    runs: tokio::sync::Mutex<()>,
}

impl CodexLimitKey {
    fn for_model(
        selection: &CatalogSelection,
        reading: &CodexCatalogReading,
        model_id: &str,
        requested_window: Option<u64>,
    ) -> Option<Self> {
        Some(Self {
            catalog: CodexCatalogKey::of(selection, reading.digest)?,
            request: CodexCalibrationRequest {
                model_id: model_id.to_owned(),
                window_tokens: reading
                    .windows
                    .get(model_id)?
                    .whole_window(requested_window)?,
            },
        })
    }

    fn measured_window(&self) -> CodexMeasuredWindow {
        CodexMeasuredWindow {
            provider_version: self.catalog.provider_version.clone(),
            model_id: self.request.model_id.clone(),
            window_tokens: self.request.window_tokens,
            catalog_digest: self.catalog.digest.to_hex().to_string(),
        }
    }
}

impl CodexCompactionLimits {
    /// The limits over the daemon's read pool and its writer's registration, their reads and
    /// measurements run on `tasks`.
    pub(crate) fn new(
        reads: Arc<DatabaseReadPool>,
        writer: Arc<PortRegistration<Arc<DatabaseWriter>>>,
        tasks: TaskTracker,
    ) -> Self {
        Self {
            reads,
            writer,
            tasks,
            limits: Mutex::default(),
            sweep: tokio::sync::OnceCell::new(),
            runs: tokio::sync::Mutex::default(),
        }
    }

    /// Return an exact measurement or start its one background read for an active session.
    pub(crate) fn limit(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        selection: &CatalogSelection,
        reading: &CodexCatalogReading,
        model_id: &str,
        requested_window: Option<u64>,
    ) -> Option<u64> {
        let key = CodexLimitKey::for_model(selection, reading, model_id, requested_window)?;
        let mut limits = lock(&self.limits);
        match limits.get(&key) {
            Some(CodexLimitState::Known(limit)) => return Some(*limit),
            Some(CodexLimitState::Pending(_) | CodexLimitState::Unknown) => return None,
            None => {}
        }
        let claim = Arc::new(selection.clone());
        limits.insert(key.clone(), CodexLimitState::Pending(Arc::clone(&claim)));
        drop(limits);
        self.settle(service, claim, reading.clone(), key);
        None
    }

    /// A draft may reuse an exact measurement but never starts a measurement.
    pub(crate) async fn read_known_limit(
        &self,
        selection: &CatalogSelection,
        reading: &CodexCatalogReading,
        model_id: &str,
        requested_window: Option<u64>,
    ) -> Option<u64> {
        let key = CodexLimitKey::for_model(selection, reading, model_id, requested_window)?;
        if let Some(CodexLimitState::Known(limit)) = lock(&self.limits).get(&key) {
            return Some(*limit);
        }
        match read_stored_codex_limit(&self.reads, &key.measured_window()).await {
            Ok(limit) => limit,
            Err(error) => {
                report_unsettled(&key, &error);
                None
            }
        }
    }

    /// Replace stale default, larger and custom limits under the same lock as the windows.
    /// Only a picker read starts measurements in advance of an actual session request.
    pub(crate) fn calibrate_catalog(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        selection: &CatalogSelection,
        reading: &CodexCatalogReading,
        offered: Option<&[ProviderModel]>,
    ) {
        let Some(catalog) = CodexCatalogKey::of(selection, reading.digest) else {
            return;
        };
        lock(&self.limits)
            .retain(|key, _| key.catalog.owner != catalog.owner || key.catalog == catalog);
        let Some(offered) = offered else {
            return;
        };
        for model in offered {
            let id = model.native_id().as_str();
            if let Some(window) = reading.windows.get(id) {
                let _default = self.limit(service, selection, reading, id, None);
                if let Some(larger) = window.larger_window() {
                    let _larger = self.limit(service, selection, reading, id, Some(larger));
                }
            }
        }
    }

    /// Drop pending claims and settled measurements for every home of a removed account.
    pub(crate) fn forget_account(&self, account: &ProviderAccountId) {
        lock(&self.limits).retain(|key, _| !key.catalog.owner.belongs_to(account));
    }

    fn settle(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        selection: Arc<CatalogSelection>,
        reading: CodexCatalogReading,
        key: CodexLimitKey,
    ) {
        let limits = Arc::clone(self);
        let service = Arc::clone(service);
        self.tasks.spawn(async move {
            limits.sweep_left_scratch(&service).await;
            let result = limits
                .read_or_measure(&service, &selection, &reading, &key)
                .await;
            let mut states = lock(&limits.limits);
            let Some(CodexLimitState::Pending(claim)) = states.get(&key) else {
                return;
            };
            if !Arc::ptr_eq(claim, &selection) {
                return;
            }
            if !selection.can_measure(&service) {
                states.remove(&key);
                return;
            }
            let state = match result {
                Ok(limit) => CodexLimitState::Known(limit),
                Err(error) => {
                    report_unsettled(&key, &*error);
                    CodexLimitState::Unknown
                }
            };
            states.insert(key, state);
        });
    }

    async fn read_or_measure(
        &self,
        service: &CodexService,
        selection: &Arc<CatalogSelection>,
        reading: &CodexCatalogReading,
        key: &CodexLimitKey,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let measured = key.measured_window();
        if let Some(limit) = read_stored_codex_limit(&self.reads, &measured).await? {
            return Ok(limit);
        }
        let run_turn = self.runs.lock().await;
        let active = || {
            selection.can_measure(service)
                && matches!(
                    lock(&self.limits).get(key),
                    Some(CodexLimitState::Pending(claim)) if Arc::ptr_eq(claim, selection)
                )
        };
        if !active() {
            return Err(Box::new(CodexCalibrationError::AccountChanged));
        }
        let catalog = compose_codex_calibration_catalog(reading, selection, &key.request)?;
        let limit = measure_codex_compaction_limit(service, &catalog, key).await?;
        drop(run_turn);
        if !active() {
            return Err(Box::new(CodexCalibrationError::AccountChanged));
        }
        let writer = self.writer.require_port()?;
        store_codex_limit(writer, &measured, limit).await?;
        Ok(limit)
    }

    async fn sweep_left_scratch(&self, service: &CodexService) {
        self.sweep
            .get_or_init(|| async {
                let data = &service.dependencies().data_folder;
                if let Err(error) = ReadFolder::recover_calibration(data, &crate::DESCRIPTOR).await {
                    tracing::warn!(kind = ?error.kind(), "could not recover abandoned calibration runs");
                }
            })
            .await;
    }
}

// Logs why `key`'s limit stays unknown.
fn report_unsettled(key: &CodexLimitKey, error: &(dyn std::error::Error + 'static)) {
    tracing::warn!(
        error,
        model = %key.request.model_id,
        version = %key.catalog.provider_version,
        "the codex compaction limit could not be read or measured"
    );
}
