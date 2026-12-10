//! The budget accountant: each session's spend, folded from its log at its first read or spend
//! check and kept, one fold at a time per session; a usage report folds the session again. Tokens
//! stay the usage record's per-run tally, and the accountant appends nothing to the log.

use std::collections::HashMap;
use std::sync::Arc;

use sidekicks_contracts::session::id::SessionId;
use sidekicks_session::budget::limits::effective_spend_limit;
use sidekicks_session::budget::spend::{SessionSpend, SessionSpendReadError, read_session_spend};
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use tokio::sync::{Mutex, watch};

use crate::daemon::configuration::DaemonConfiguration;

/// Why a session's spend could not be served.
#[derive(Debug, thiserror::Error)]
#[expect(
    dead_code,
    reason = "the tree read, the cost receipt, the per-account read and the spend hold's check \
              read the accountant once the daemon's start builds it"
)]
pub(crate) enum BudgetAccountantError {
    /// The fold's read failed.
    #[error(transparent)]
    Read(#[from] SessionSpendReadError),
    /// The session's own limits could not be read.
    #[error("the session's limits could not be read")]
    Limits(#[source] rusqlite::Error),
    /// The read pool did not run the read.
    #[error("the read pool did not run the spend read")]
    Pool(#[from] DatabaseReadError),
}

/// Each session's spend, folded once from its log and kept, the one total every spend read takes.
#[expect(
    dead_code,
    reason = "the tree read, the cost receipt, the per-account read and the spend hold's check \
              read the accountant once the daemon's start builds it"
)]
pub(crate) struct BudgetAccountant {
    pool: Arc<DatabaseReadPool>,
    // The configuration as it stands, whose spend limit holds where a session set none.
    configuration: watch::Receiver<DaemonConfiguration>,
    // One fold at a time per session, so a report's fold never lands under an older one; held
    // across the fold's read, never across another session's.
    folds: KeyedLock<SessionId>,
    // Each session folded so far, locked only to read or replace an entry.
    folded: Mutex<HashMap<SessionId, SessionSpend>>,
}

impl BudgetAccountant {
    /// An accountant folding through `pool`, holding no session yet, whose spend check reads the
    /// configuration's limit from `configuration` where a session set none.
    #[expect(dead_code, reason = "the daemon's start, which builds the accountant")]
    pub(crate) fn new(
        pool: Arc<DatabaseReadPool>,
        configuration: watch::Receiver<DaemonConfiguration>,
    ) -> Self {
        Self {
            pool,
            configuration,
            folds: KeyedLock::new(),
            folded: Mutex::new(HashMap::new()),
        }
    }

    /// `session_id`'s spend, folded from its log at the first call and kept after.
    /// Fails with [`BudgetAccountantError`] when the fold's read does.
    #[expect(
        dead_code,
        reason = "the tree read, the cost receipt and the per-account read"
    )]
    pub(crate) async fn session_spend(
        &self,
        session_id: &SessionId,
    ) -> Result<SessionSpend, BudgetAccountantError> {
        let _fold = self.folds.acquire(*session_id).await;
        if let Some(spend) = self.folded.lock().await.get(session_id) {
            return Ok(spend.clone());
        }
        let spend = self.fold(session_id).await?;
        self.folded.lock().await.insert(*session_id, spend.clone());
        Ok(spend)
    }

    /// Whether `session_id`'s committed spend has reached its spend limit: its own, else the
    /// configuration's; never with no limit. Folds the session at its first check, so a session
    /// over its limit before a restart is held at its next admission.
    /// Fails with [`BudgetAccountantError`] when the limits' read or the fold's does.
    #[expect(dead_code, reason = "the spend hold's check at admission and continue")]
    pub(crate) async fn is_at_spend_limit(
        &self,
        session_id: &SessionId,
    ) -> Result<bool, BudgetAccountantError> {
        let configured = self.configuration.borrow().spend_limit_usd_micros;
        let session = *session_id;
        let limit = self
            .pool
            .read(ReadLength::Short, move |reader| {
                effective_spend_limit(reader, session, configured)
                    .map_err(BudgetAccountantError::Limits)
            })
            .await?;
        let Some(limit) = limit else {
            return Ok(false);
        };
        let spend = self.session_spend(session_id).await?;
        Ok(spend.committed.0.get() >= limit.0.get())
    }

    /// Takes a usage report on `session_id`: the session is folded again from the log the report
    /// was written to, so each priced row counts once wherever it arrives.
    /// Fails with [`BudgetAccountantError`] when the fold's read does.
    #[expect(
        dead_code,
        reason = "the usage record's reports, once it hands them on"
    )]
    pub(crate) async fn record_report(
        &self,
        session_id: &SessionId,
    ) -> Result<(), BudgetAccountantError> {
        let _fold = self.folds.acquire(*session_id).await;
        let spend = self.fold(session_id).await?;
        self.folded.lock().await.insert(*session_id, spend);
        Ok(())
    }

    /// Drops `session_id`'s kept spend, for a session whose log is gone.
    #[expect(
        dead_code,
        reason = "the session purge, once it reaches the accountant"
    )]
    pub(crate) async fn forget(&self, session_id: &SessionId) {
        let _fold = self.folds.acquire(*session_id).await;
        self.folded.lock().await.remove(session_id);
    }

    #[expect(
        dead_code,
        reason = "the accessor and the reports, once the daemon's start builds it"
    )]
    async fn fold(&self, session_id: &SessionId) -> Result<SessionSpend, BudgetAccountantError> {
        let session_id = *session_id;
        self.pool
            .read(ReadLength::Long, move |reader| {
                read_session_spend(reader, &session_id).map_err(BudgetAccountantError::from)
            })
            .await
    }
}
