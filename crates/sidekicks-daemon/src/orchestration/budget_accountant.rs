//! Session limits, spend checks and receipts all take one snapshot. Reusing a total beyond
//! the snapshot could lose a late price after close or show an account's old billing mode.

use std::sync::Arc;

use sidekicks_contracts::session::cost::{SessionBudgetState, SessionCostReceipt, UsdMicros};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_ipc::not_found::session::session_not_found;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_session::budget::limits::{SessionLimits, read_session_limits};
use sidekicks_session::budget::spend::{
    SessionSpendReadError, read_session_spend, unpriced_permission_checks,
};
use sidekicks_session::directory::lookups::session_exists;
use sidekicks_session::run::agent::read_session_lead;
use sidekicks_std::keyed_lock::KeyedLock;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::events::session::read::{DamagedFromSequenceReader, session_read_bound};
use tokio::sync::watch;

use crate::daemon::configuration::DaemonConfiguration;

pub(crate) mod account_usage;
pub(crate) mod limits;

#[derive(Debug, thiserror::Error)]
enum BudgetAccountantError {
    #[error("the session does not exist")]
    Missing(SessionId),
    #[error(transparent)]
    Read(#[from] SessionSpendReadError),
    #[error("the session's limits or lead could not be read")]
    Session(#[from] rusqlite::Error),
    #[error("the read pool did not run the spend read")]
    Pool(#[from] DatabaseReadError),
}

impl From<BudgetAccountantError> for HandlerError {
    fn from(error: BudgetAccountantError) -> Self {
        match error {
            BudgetAccountantError::Missing(id) => session_not_found(&id).into(),
            BudgetAccountantError::Read(_)
            | BudgetAccountantError::Session(_)
            | BudgetAccountantError::Pool(_) => Self::Internal(Box::new(error)),
        }
    }
}

/// Serves the same spend fold for the inspector and every admission and report.
pub(crate) struct BudgetAccountant {
    pool: Arc<DatabaseReadPool>,
    configuration: watch::Receiver<DaemonConfiguration>,
    damage: Arc<DamagedFromSequenceReader>,
    folds: KeyedLock<SessionId>,
}

impl BudgetAccountant {
    /// Reads session defaults from the live configuration until the session has its own limits.
    pub(crate) fn new(
        pool: Arc<DatabaseReadPool>,
        configuration: watch::Receiver<DaemonConfiguration>,
        damage: Arc<DamagedFromSequenceReader>,
    ) -> Self {
        Self {
            pool,
            configuration,
            damage,
            folds: KeyedLock::new(),
        }
    }

    /// Committed spend, agent shares and the effective limits for an existing session.
    pub(crate) async fn budget(
        &self,
        session_id: SessionId,
    ) -> Result<SessionBudgetState, HandlerError> {
        Ok(self.receipt(session_id).await?.session_total)
    }

    /// The one limit reached, if any. An unlimited session needs no fold at admission.
    pub(crate) async fn is_at_spend_limit(
        &self,
        session_id: SessionId,
    ) -> Result<Option<UsdMicros>, HandlerError> {
        let Some(receipt) = self.read(session_id, true).await? else {
            return Ok(None);
        };
        let budget = receipt.session_total;
        Ok(budget
            .spend_limit_usd_micros
            .filter(|limit| budget.committed_spend_usd_micros.0 >= limit.0))
    }

    /// One session's receipt in order of first use with its current provider first.
    pub(crate) async fn receipt(
        &self,
        session_id: SessionId,
    ) -> Result<SessionCostReceipt, HandlerError> {
        Ok(self
            .read(session_id, false)
            .await?
            .expect("the inspector reads unlimited sessions too"))
    }

    async fn read(
        &self,
        session_id: SessionId,
        only_limited: bool,
    ) -> Result<Option<SessionCostReceipt>, BudgetAccountantError> {
        let _guard = self.folds.acquire(session_id).await;
        let defaults = {
            let configuration = self.configuration.borrow();
            SessionLimits {
                spend_limit: configuration.spend_limit_usd_micros,
                tokens_per_run: configuration.tokens_per_run,
            }
        };
        let bound = session_read_bound(&*self.damage, &session_id, None);
        self.pool
            .read(ReadLength::Long, move |reader| {
                let snapshot = reader.unchecked_transaction()?;
                if !session_exists(&snapshot, &session_id)? {
                    return Err(BudgetAccountantError::Missing(session_id));
                }
                let limits = read_session_limits(&snapshot, session_id)?.unwrap_or(defaults);
                if only_limited && limits.spend_limit.is_none() {
                    return Ok(None);
                }
                let spend = read_session_spend(&snapshot, &session_id)?;
                let mut providers = spend.providers;
                if providers.len() > 1
                    && !only_limited
                    && let Some(lead) = read_session_lead(&snapshot, &session_id, bound)?
                    && let Some(index) = providers
                        .iter()
                        .position(|provider| provider.provider_name == lead.binding.provider_name)
                {
                    providers[..=index].rotate_right(1);
                }
                let has_unpriced_permission_checks = !only_limited
                    && unpriced_permission_checks(&snapshot, session_id, bound)?.is_some();
                snapshot.commit()?;
                Ok(Some(SessionCostReceipt {
                    session_total: SessionBudgetState {
                        session_id,
                        spend_limit_usd_micros: limits.spend_limit,
                        tokens_per_run: limits.tokens_per_run,
                        committed_spend_usd_micros: spend.committed,
                        agent_spend: spend.agent_spend,
                    },
                    providers,
                    has_unpriced_permission_checks,
                }))
            })
            .await
    }
}
