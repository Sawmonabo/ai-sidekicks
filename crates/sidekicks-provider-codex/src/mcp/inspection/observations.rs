//! Share native discovery across reads of the same Codex home. A driver keeps only its
//! recent answers and never the declarations, command arguments or addresses that produced them.

use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use lru::LruCache;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_std::mutex_lock::lock;
use tokio::sync::OnceCell;
use tokio::time::Instant;

use crate::mcp::apps::AppsReading;
use crate::mcp::policy::Report;
use crate::service::home::CodexServiceHome;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

const MAX_AGE: Duration = Duration::from_secs(30);

/// Bounded reports for one registry. Transient services on the same home share their work.
pub(crate) struct CodexMcpObservations {
    /// One policy report per home and working folder.
    pub(in crate::mcp) policy: Recent<Report>,
    /// Installed apps and their tools on each browser account.
    pub(in crate::mcp) apps: Recent<AppsReading>,
}

type Location = (CodexServiceHome, Option<PlacedPath>);

/// Policy follows a folder across transient services. Apps belong to one live login.
#[derive(Clone, Copy)]
pub(in crate::mcp) enum ObservationSource<'a> {
    /// The working root, if the report is for a project.
    Policy(Option<&'a PlacedPath>),
    /// The payer held on this connection, including on the switching home.
    Apps(&'a ProviderAccountId, &'a Arc<CodexAppServerConnection>),
}

/// A slot can be shared while its configuration and login remain current.
pub(in crate::mcp) struct Recent<T> {
    entries: Mutex<LruCache<Location, Arc<Observation<T>>>>,
    // One native read at a time, even across concurrent requests for different accounts.
    turn: tokio::sync::Mutex<()>,
}

type Reading<T> = Result<(Instant, Arc<T>), Arc<CodexError>>;

struct Observation<T> {
    configuration: blake3::Hash,
    app_account: Option<ProviderAccountId>,
    connection: Weak<CodexAppServerConnection>,
    result: OnceCell<Reading<T>>,
}

impl Default for CodexMcpObservations {
    fn default() -> Self {
        Self {
            policy: Recent::new(128),
            apps: Recent::new(8),
        }
    }
}

impl CodexMcpObservations {
    /// Discard the account's reports in every place after a sign-in change or retirement.
    pub(crate) fn forget_account(&self, account: &ProviderAccountId) {
        self.policy.forget_account(account);
        self.apps.forget_account(account);
    }
}

impl<T> Recent<T> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: Mutex::new(LruCache::new(
                NonZeroUsize::new(capacity).expect("each cache holds at least one report"),
            )),
            turn: tokio::sync::Mutex::new(()),
        }
    }

    /// A refresh joins a pending read and accepts only a result completed since it began.
    /// Failure reaches every waiter and leaves no cached answer for the next attempt.
    pub(in crate::mcp) async fn read<F: Future<Output = Result<T, CodexError>>>(
        &self,
        home: &CodexServiceHome,
        source: ObservationSource<'_>,
        configuration: blake3::Hash,
        refreshed_since: Option<Instant>,
        read: impl FnOnce() -> F,
    ) -> Result<Arc<T>, CodexError> {
        // A reconnect can overtake config/read. Keep the old socket's result out of
        // the replacement's reads without keeping the socket alive.
        let (root, app_account, connection) = match source {
            ObservationSource::Policy(root) => (root, None, Weak::new()),
            ObservationSource::Apps(account, connection) => {
                (None, Some(account), Arc::downgrade(connection))
            }
        };
        let key = (home.clone(), root.cloned());
        let slot = {
            let mut entries = lock(&self.entries);
            if let Some(slot) = entries.get(&key)
                && slot.configuration == configuration
                && slot.app_account.as_ref() == app_account
                && slot.connection.ptr_eq(&connection)
                && slot.result.get().is_none_or(|result| {
                    result.as_ref().is_ok_and(|(at, _)| {
                        at.elapsed() < MAX_AGE && refreshed_since.is_none_or(|start| *at >= start)
                    })
                })
            {
                Arc::clone(slot)
            } else {
                let slot = Arc::new(Observation {
                    configuration,
                    app_account: app_account.cloned(),
                    connection,
                    result: OnceCell::new(),
                });
                entries.put(key.clone(), Arc::clone(&slot));
                slot
            }
        };
        let result = slot
            .result
            .get_or_init(|| async {
                let _turn = self.turn.lock().await;
                // Only the initializer needs a native read, once its turn begins.
                read()
                    .await
                    .map(|value| (Instant::now(), Arc::new(value)))
                    .map_err(Arc::new)
            })
            .await;
        match result {
            Ok((_, value)) => Ok(Arc::clone(value)),
            Err(error) => {
                let mut entries = lock(&self.entries);
                if entries
                    .peek(&key)
                    .is_some_and(|entry| Arc::ptr_eq(entry, &slot))
                {
                    entries.pop(&key);
                }
                Err(CodexError::Transport {
                    detail: "Codex could not report the tool servers on this home.".to_owned(),
                    cause: Some(Box::new(Arc::clone(error))),
                })
            }
        }
    }

    fn forget_account(&self, account: &ProviderAccountId) {
        let mut entries = lock(&self.entries);
        let removed: Vec<_> = entries
            .iter()
            .filter(|((home, _), slot)| {
                slot.app_account
                    .as_ref()
                    .or_else(|| home.provider_account_id())
                    == Some(account)
            })
            .map(|(location, _)| location.clone())
            .collect();
        for location in removed {
            entries.pop(&location);
        }
    }
}
