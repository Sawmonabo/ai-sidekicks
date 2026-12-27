//! New subscribers see the current count or the last outcome, including after a service restart.

use std::borrow::Cow;
use std::sync::Arc;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::provider::import::{
    ProviderImportId, ProviderImportOutcome, ProviderImportProgress, SessionImportStartRequest,
    SessionImportStartResponse,
};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_ipc::stream::latest_value::{LatestValueOutlet, LatestValueOutlets};
use sidekicks_std::mutex_lock::lock;
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement};
use tokio_util::sync::CancellationToken;

use super::scan::refused;
use super::{ImportReadError, SessionImports, internal};

#[derive(Default)]
pub(super) struct ProviderProgress {
    outlets: LatestValueOutlets<ProviderImportProgress>,
    latest: Option<ProviderImportProgress>,
    stop: Option<CancellationToken>,
}

impl ProviderProgress {
    fn publish(&mut self, message: ProviderImportProgress) {
        self.outlets.send(&message);
        self.latest = Some(message);
    }
}

impl SessionImports {
    pub(super) async fn start(
        self: Arc<Self>,
        request: SessionImportStartRequest,
    ) -> Result<SessionImportStartResponse, HandlerError> {
        let provider = request.provider.clone();
        self.providers.lookup(&provider)?;
        if let Some(ProviderImportProgress::Progress { import_id, .. }) = lock(&self.progress)
            .get(&provider)
            .and_then(|progress| progress.latest.as_ref())
        {
            return Ok(SessionImportStartResponse {
                import_id: import_id.clone(),
            });
        }
        let stop = CancellationToken::new();
        let import_id =
            ProviderImportId::new(mint_uuid_v7().to_string()).expect("a UUID fits an import id");
        let start = ProviderImportProgress::Progress {
            provider: provider.clone(),
            import_id: import_id.clone(),
            read: SafeInt::ZERO,
        };
        // Acknowledging or emitting the id promises that a fresh connection can recover it.
        self.save(&provider, &start).await?;
        {
            let mut providers = lock(&self.progress);
            let progress = providers.entry(provider.clone()).or_default();
            progress.stop = Some(stop.clone());
            progress.publish(start);
        }
        let response = SessionImportStartResponse {
            import_id: import_id.clone(),
        };
        tokio::spawn(async move {
            let outcome = self.run(request, &import_id, &stop).await;
            let mut settled = ProviderImportProgress::Settled {
                provider: provider.clone(),
                import_id,
                settlement: outcome,
            };
            if let Err(error) = self.save(&provider, &settled).await {
                tracing::error!(%error, "the provider import outcome could not be saved");
                if let ProviderImportProgress::Settled { settlement, .. } = &mut settled {
                    *settlement = refused(&error);
                }
            }
            let mut providers = lock(&self.progress);
            let progress = providers.entry(provider).or_default();
            progress.stop = None;
            progress.publish(settled);
        });
        Ok(response)
    }

    pub(super) fn report(&self, provider: &ProviderId, import_id: &ProviderImportId, read: usize) {
        lock(&self.progress)
            .entry(provider.clone())
            .or_default()
            .publish(ProviderImportProgress::Progress {
                provider: provider.clone(),
                import_id: import_id.clone(),
                read: SafeInt::from_usize(read),
            });
    }

    pub(super) fn stop(&self, id: &ProviderImportId) {
        for progress in lock(&self.progress).values() {
            if let Some(ProviderImportProgress::Progress { import_id, .. }) = &progress.latest
                && import_id == id
                && let Some(stop) = &progress.stop
            {
                stop.cancel();
                return;
            }
        }
    }

    pub(super) async fn follow(
        self: Arc<Self>,
        provider: ProviderId,
        outlet: LatestValueOutlet<ProviderImportProgress>,
    ) -> Result<impl FnOnce() + Send + 'static, HandlerError> {
        if !lock(&self.progress).contains_key(&provider) {
            // A saved start may still be entering the live map. Let that admission finish
            // before interpreting a persisted start as interrupted.
            let _opening = self.starts.acquire(provider.clone()).await;
            let stored = self.load(provider.clone()).await?;
            lock(&self.progress)
                .entry(provider.clone())
                .or_insert_with(|| ProviderProgress {
                    latest: stored,
                    ..ProviderProgress::default()
                });
        }
        let id = {
            let mut providers = lock(&self.progress);
            let progress = providers.entry(provider.clone()).or_default();
            if let Some(latest) = &progress.latest {
                outlet.send(latest.clone());
            }
            progress.outlets.attach(outlet)
        };
        Ok(move || {
            if let Some(progress) = lock(&self.progress).get_mut(&provider) {
                progress.outlets.detach(id);
            }
        })
    }

    async fn load(
        &self,
        provider: ProviderId,
    ) -> Result<Option<ProviderImportProgress>, HandlerError> {
        let stored =
            self.reads
                .read(ReadLength::Short, move |reader| {
                    Ok::<_, ImportReadError>(reader.prepare_cached(
                "SELECT progress FROM provider_import_progress WHERE provider_name = ?",
            )?.query_row([provider.as_str()], |row| row.get::<_, String>(0)).optional()?)
                })
                .await
                .map_err(internal)?;
        let message = stored
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(internal)?;
        Ok(match message {
            Some(ProviderImportProgress::Progress {
                provider,
                import_id,
                ..
            }) => Some(ProviderImportProgress::Settled {
                provider,
                import_id,
                settlement: ProviderImportOutcome::Stopped {},
            }),
            other => other,
        })
    }

    async fn save(
        &self,
        provider: &ProviderId,
        message: &ProviderImportProgress,
    ) -> Result<(), HandlerError> {
        let text = serde_json::to_string(message).map_err(internal)?;
        self.writer
            .write(vec![WriteStatement {
                sql: Cow::Borrowed(
                    "INSERT INTO provider_import_progress(provider_name, progress) VALUES (?, ?)
                 ON CONFLICT(provider_name) DO UPDATE SET progress = excluded.progress",
                ),
                bindings: StatementBindings::Positional(vec![
                    provider.as_str().to_owned().into(),
                    text.into(),
                ]),
                expected_row_count: Some(1),
            }])
            .await
            .map_err(internal)?;
        Ok(())
    }
}
