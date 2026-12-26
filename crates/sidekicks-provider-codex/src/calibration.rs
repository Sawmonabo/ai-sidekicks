//! Where Codex compacts each model on each window, which no request reports: measured by a
//! calibration run for every model the picker offers from an account's catalog, at each read of
//! the picker's list, stored by build, model, window and the catalog's digest, and answered from
//! memory, each account's catalog kept apart. A limit is settled once per catalog: one that failed
//! is tried again only once its build prints another catalog for its account, or in the next
//! daemon run, and a settle whose catalog was replaced meanwhile is done again on the newer one. A
//! limit a session asks for that no read settled is settled on its first ask. A reading made
//! meanwhile falls back to Codex's default point.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_provider::account::read_folder::ReadFolder;
use sidekicks_std::mutex_lock::lock;
use sidekicks_std::port_registration::PortRegistration;
use sidekicks_store::database::connection::read_pool::DatabaseReadPool;
use sidekicks_store::database::writer::DatabaseWriter;
use tokio_util::task::TaskTracker;

use crate::calibration::measurement::{
    CodexCalibrationError, CodexCalibrationRequest, compose_codex_calibration_catalog,
    measure_codex_compaction_limit, read_codex_service_catalog,
};
use crate::calibration::store::{CodexMeasuredWindow, read_stored_codex_limit, store_codex_limit};
use crate::model_windows::CodexCatalogReading;
use crate::service::command::CodexCatalogOwner;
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
}

/// One limit's key in memory: its catalog's key, the model and the larger window the session
/// chose, `None` for the model's default.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CodexLimitKey {
    catalog: CodexCatalogKey,
    request: CodexCalibrationRequest,
}

/// Where one limit stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CodexLimitState {
    /// Read or measured now, by the one settle the key runs at a time.
    Pending,
    /// Known, in tokens, for the catalog of `digest`.
    Known { limit: u64, digest: blake3::Hash },
    /// Its read and measurement failed on the catalog of `digest`, `None` where no catalog could
    /// be read; it stays unknown until its build prints another catalog for its account.
    Unknown { digest: Option<blake3::Hash> },
}

/// The Codex compaction limits of one driver, shared by every session.
pub(crate) struct CodexCompactionLimits {
    reads: Arc<DatabaseReadPool>,
    writer: Arc<PortRegistration<Arc<DatabaseWriter>>>,
    tasks: TaskTracker,
    limits: Mutex<HashMap<CodexLimitKey, CodexLimitState>>,
    // The catalog each build last printed for each account in this daemon run, with its digest.
    catalogs: Mutex<HashMap<CodexCatalogKey, (blake3::Hash, CodexCatalogReading)>>,
    // Recover abandoned native runs once. A guest sweeps only on active calibration.
    sweep: tokio::sync::OnceCell<()>,
    // Serialize calibration requests through scratch cleanup.
    runs: tokio::sync::Mutex<()>,
}

impl CodexLimitKey {
    fn for_model(
        service: &CodexService,
        model_id: &str,
        requested_window: Option<u64>,
    ) -> Option<Self> {
        let provider_version = service.version_reading()?.report.raw_version;
        Some(Self {
            catalog: CodexCatalogKey {
                provider_version,
                owner: CodexCatalogOwner::of(service),
            },
            request: CodexCalibrationRequest {
                model_id: model_id.to_owned(),
                requested_window,
            },
        })
    }

    fn measured_window(&self, window_tokens: u64, digest: blake3::Hash) -> CodexMeasuredWindow {
        CodexMeasuredWindow {
            provider_version: self.catalog.provider_version.clone(),
            model_id: self.request.model_id.clone(),
            window_tokens,
            catalog_digest: digest.to_hex().to_string(),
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
            catalogs: Mutex::default(),
            sweep: tokio::sync::OnceCell::new(),
            runs: tokio::sync::Mutex::default(),
        }
    }

    /// The limit, in tokens, at which `service`'s Codex build compacts `model_id` on the window
    /// the session runs, `requested_window` where it chose the larger one, on the catalog of the
    /// account the service runs on; `None` while it is read or measured, after both failed, or for
    /// a service whose build is unread. A first ask starts the read, and the measurement where
    /// nothing is stored, in the background.
    pub(crate) fn limit(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        model_id: &str,
        requested_window: Option<u64>,
    ) -> Option<u64> {
        let key = CodexLimitKey::for_model(service, model_id, requested_window)?;
        let mut limits = lock(&self.limits);
        match limits.get(&key) {
            Some(CodexLimitState::Known { limit, .. }) => return Some(*limit),
            Some(CodexLimitState::Pending | CodexLimitState::Unknown { .. }) => return None,
            None => {}
        }
        limits.insert(key.clone(), CodexLimitState::Pending);
        drop(limits);
        self.settle(service, key);
        None
    }

    /// Reads an existing measurement for this catalog and window, including one from a previous
    /// run. A draft starts no calibration and keeps the catalog's point on a failed database read.
    pub(crate) async fn read_known_limit(
        &self,
        service: &CodexService,
        model_id: &str,
        requested_window: Option<u64>,
        window_tokens: u64,
        digest: blake3::Hash,
    ) -> Option<u64> {
        let key = CodexLimitKey::for_model(service, model_id, requested_window)?;
        if let Some(CodexLimitState::Known {
            limit,
            digest: measured,
        }) = lock(&self.limits).get(&key)
            && digest == *measured
        {
            return Some(*limit);
        }
        let measured = key.measured_window(window_tokens, digest);
        match read_stored_codex_limit(&self.reads, &measured).await {
            Ok(limit) => limit,
            Err(error) => {
                report_unsettled(&key, &error);
                None
            }
        }
    }

    /// Measures where `service`'s build compacts each model of `offered`, the picker's list, that
    /// `catalog` lists, and each model a limit is already kept for on that catalog's account, on
    /// its default window and on its larger one, in the background: each limit not settled yet,
    /// and each one settled on another catalog, the one a settle under way runs aside.
    pub(crate) fn calibrate_catalog(
        self: &Arc<Self>,
        service: &Arc<CodexService>,
        provider_version: &str,
        catalog: &CodexCatalogReading,
        digest: blake3::Hash,
        offered: &[ProviderModel],
    ) {
        let catalog_key = CodexCatalogKey {
            provider_version: provider_version.to_owned(),
            owner: catalog.owner.clone(),
        };
        // `limits` is taken before `catalogs` wherever both are held, so a settle reads the
        // catalog and stores its limit with no newer catalog put in between.
        let mut limits = lock(&self.limits);
        lock(&self.catalogs).insert(catalog_key.clone(), (digest, catalog.clone()));
        let keys = list_catalog_keys(&catalog_key, catalog)
            .into_iter()
            .filter(|key| {
                limits.contains_key(key)
                    || offered
                        .iter()
                        .any(|model| model.id.as_str() == key.request.model_id)
            })
            .collect();
        let due = select_due_limits(&limits, keys, digest);
        for key in &due {
            limits.insert(key.clone(), CodexLimitState::Pending);
        }
        drop(limits);
        for key in due {
            self.settle(service, key);
        }
    }

    /// Drops the catalogs and limits for a removed account in every place. A settle under
    /// way for it then may still keep the catalog and the limit it reads before its service stops.
    pub(crate) fn forget_account(&self, account: &ProviderAccountId) {
        // `limits` before `catalogs`, as wherever both are held.
        let mut limits = lock(&self.limits);
        limits.retain(|key, _state| !key.catalog.owner.belongs_to(account));
        lock(&self.catalogs).retain(|key, _catalog| !key.owner.belongs_to(account));
    }

    // Reads or measures `key`'s limit in the background on its catalog's newest read and keeps
    // what came of it; a result whose catalog was replaced meanwhile is dropped and the limit
    // settled again on the newer one.
    fn settle(self: &Arc<Self>, service: &Arc<CodexService>, key: CodexLimitKey) {
        let compaction_limits = Arc::clone(self);
        let service = Arc::clone(service);
        self.tasks.spawn(async move {
            compaction_limits.sweep_left_scratch(&service).await;
            loop {
                let (digest, state) = compaction_limits.read_or_measure(&service, &key).await;
                let mut limits = lock(&compaction_limits.limits);
                let current = lock(&compaction_limits.catalogs)
                    .get(&key.catalog)
                    .map(|(current, _catalog)| *current);
                if digest.is_none() || digest == current {
                    limits.insert(key, state);
                    return;
                }
                drop(limits);
            }
        });
    }

    // The stored limit of `key`'s build, model and window on its catalog's newest read, the
    // service's own read now where none was, else one measured now and stored, with the digest of
    // the catalog it settled on; a failure is logged and settles the limit unknown.
    async fn read_or_measure(
        &self,
        service: &CodexService,
        key: &CodexLimitKey,
    ) -> (Option<blake3::Hash>, CodexLimitState) {
        let catalog = match self.catalog_of(service, &key.catalog).await {
            Ok(catalog) => catalog,
            Err(error) => {
                report_unsettled(key, &*error);
                return (None, CodexLimitState::Unknown { digest: None });
            }
        };
        let digest = blake3::hash(catalog.dump.as_bytes());
        let state = match self
            .read_or_measure_on(service, key, &catalog, digest)
            .await
        {
            Ok(limit) => CodexLimitState::Known { limit, digest },
            Err(error) => {
                report_unsettled(key, &*error);
                CodexLimitState::Unknown {
                    digest: Some(digest),
                }
            }
        };
        (Some(digest), state)
    }

    // The newest catalog of `key`'s build and account, read from `service` and kept where no read
    // gave one yet. Fails where the read fails, or where the service now runs on another account.
    async fn catalog_of(
        &self,
        service: &CodexService,
        key: &CodexCatalogKey,
    ) -> Result<CodexCatalogReading, Box<dyn std::error::Error + Send + Sync>> {
        if let Some((_digest, catalog)) = lock(&self.catalogs).get(key) {
            return Ok(catalog.clone());
        }
        let catalog = read_codex_service_catalog(service).await?;
        if catalog.owner != key.owner {
            return Err(Box::new(CodexCalibrationError::AccountChanged));
        }
        let digest = blake3::hash(catalog.dump.as_bytes());
        Ok(lock(&self.catalogs)
            .entry(key.clone())
            .or_insert((digest, catalog))
            .1
            .clone())
    }

    async fn read_or_measure_on(
        &self,
        service: &CodexService,
        key: &CodexLimitKey,
        catalog: &CodexCatalogReading,
        digest: blake3::Hash,
    ) -> Result<u64, Box<dyn std::error::Error + Send + Sync>> {
        let catalog = compose_codex_calibration_catalog(catalog, &key.request)?;
        let measured = key.measured_window(catalog.window_tokens, digest);
        if let Some(limit) = read_stored_codex_limit(&self.reads, &measured).await? {
            return Ok(limit);
        }
        let run_turn = self.runs.lock().await;
        let limit =
            measure_codex_compaction_limit(service, &catalog, &key.request.model_id).await?;
        drop(run_turn);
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

// Every limit `catalog` lists under `catalog_key`: each model's default window, and its larger one
// where it offers one.
fn list_catalog_keys(
    catalog_key: &CodexCatalogKey,
    catalog: &CodexCatalogReading,
) -> Vec<CodexLimitKey> {
    catalog
        .windows
        .iter()
        .flat_map(|(model_id, window)| {
            std::iter::once(None)
                .chain(window.larger_window().map(Some))
                .map(|requested_window| CodexLimitKey {
                    catalog: catalog_key.clone(),
                    request: CodexCalibrationRequest {
                        model_id: model_id.clone(),
                        requested_window,
                    },
                })
        })
        .collect()
}

// The limits of `keys` a read of the catalog of `digest` settles: each never settled, and each
// settled, known or failed, on another catalog; one under way is left to its settle.
fn select_due_limits(
    limits: &HashMap<CodexLimitKey, CodexLimitState>,
    keys: Vec<CodexLimitKey>,
    digest: blake3::Hash,
) -> Vec<CodexLimitKey> {
    keys.into_iter()
        .filter(|key| match limits.get(key) {
            None => true,
            Some(CodexLimitState::Pending) => false,
            Some(CodexLimitState::Known {
                digest: settled, ..
            }) => *settled != digest,
            Some(CodexLimitState::Unknown { digest: settled }) => *settled != Some(digest),
        })
        .collect()
}
