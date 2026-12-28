//! An account's removal: refused while a session runs on the account or a workflow step waits on
//! it, naming the sessions or the workflow runs, then its intent marked, the provider's first
//! account left made current in that same write where the account was current. Each driver
//! releases the account before the sealed token is destroyed and the row, quota readings and
//! usage turns are deleted. A mark beside the homes identifies the kept home without changing
//! it. The startup sweep finishes an interrupted removal.

use std::borrow::Cow;
use std::error::Error;
use std::io;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use rusqlite::OptionalExtension;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::methods::ProviderAccountInUseDetails;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::list::BoundedVec;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;
use sidekicks_contracts::workflow::run::status::{WorkflowStepStatus, WorkflowWaitCause};
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::HandlerError;
use sidekicks_std::file::{BlockingStepError, run_on_blocking_thread};
use sidekicks_store::database::connection::read_pool::ReadLength;
use sidekicks_store::database::statement::{
    DATABASE_NOW_SQL, StatementBindings, WriteStatement, text_binding,
};
use sidekicks_store::database::stored_column::{returned_parsed, text_column};

use super::publication::DefaultChoice;
use super::record::ACCOUNT_ORDER_SQL;
use super::{ProviderAccountRegistry, RegisteredAccount, StoredValueRefused, refusal_or_failure};
use crate::account::credential_home::marks::{is_minted_id, mark_removed};
use crate::account::credential_home::{CredentialHome, home_path};
use crate::account::errors::ProviderAccountRegistryError;
use crate::account::home_lock::AccountHomeLock;
use crate::account::observer::AccountLiveTurns;
use crate::account::sign_in::InFlightGuard;
use crate::account::token_custody::{ProviderTokenCustody, TokenCustodyError};
use crate::account::usage_turns::sightings::release_account_sightings_statement;
use crate::driver::contract::error::DriverError;
use crate::driver::registry::ProviderRegistry;

// Every row, those whose removal has begun included.
const SELECT_ACCOUNT_REMOVAL_INTENTS_SQL: &str =
    "SELECT account_id, removal_intent, credential_home_path FROM provider_accounts
      ORDER BY account_id";

const SELECT_MARKED_ACCOUNT_SQL: &str =
    "SELECT provider, credential_home_path, credential_home_identity, distribution_homes
       FROM provider_accounts WHERE account_id = @account_id AND removal_intent = 1";

const DELETE_MARKED_ACCOUNT_SQL: &str =
    "DELETE FROM provider_accounts WHERE account_id = @account_id AND removal_intent = 1";

// The steps parked waiting on the account.
static WAITING_STEPS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "FROM workflow_steps
   WHERE wait_account_id = @account_id AND status = '{waiting}' AND wait_cause = '{account}'",
        waiting = <&'static str>::from(WorkflowStepStatus::Waiting),
        account = <&'static str>::from(WorkflowWaitCause::Account),
    )
});

// A step parked on the account holds its removal: it expects no row.
static WAITING_STEP_GUARD_SQL: LazyLock<String> =
    LazyLock::new(|| format!("SELECT 1 {}", *WAITING_STEPS_SQL));

static SELECT_WAITING_WORKFLOW_RUNS_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT DISTINCT workflow_run_id {} ORDER BY workflow_run_id",
        *WAITING_STEPS_SQL
    )
});

// The row's current mark goes with it, before another row takes it, so the one-current index never
// sees two.
static MARK_REMOVAL_INTENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET removal_intent = 1, is_default = 0, updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = @account_id AND removal_intent = 0
  RETURNING provider"
    )
});

// A provider left with no current account, as the mark above leaves it where the marked row held
// it, makes its first account left current, in the order the registry lists them; none where none
// is left.
static MAKE_NEW_CURRENT_SQL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "UPDATE provider_accounts
     SET is_default = 1, updated_at = {DATABASE_NOW_SQL}
   WHERE account_id = (
           SELECT heir.account_id FROM provider_accounts AS heir
            WHERE heir.provider =
                    (SELECT provider FROM provider_accounts WHERE account_id = @account_id)
              AND heir.removal_intent = 0
            {ACCOUNT_ORDER_SQL}
            LIMIT 1)
     AND NOT EXISTS (
           SELECT 1 FROM provider_accounts AS held
            WHERE held.provider = provider_accounts.provider AND held.is_default = 1)
  RETURNING account_id"
    )
});

/// Every stored account id split by its removal intent: the registered accounts, and those whose
/// removal has begun.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AccountIdsByRemovalIntent {
    /// Accounts not marked for removal.
    pub registered: Vec<ProviderAccountId>,
    /// Accounts marked for removal whose rows are still stored.
    pub marked: Vec<ProviderAccountId>,
}

/// What an account's removal marked: the provider whose account it removes and the account the
/// marking write made that provider's current one, `None` where it made none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarkedRemoval {
    /// The removed account's provider.
    pub provider: ProviderId,
    /// The account made current.
    pub new_current: Option<ProviderAccountId>,
}

/// How the removal changed ownership of the current account's pending moves.
pub enum RemovalChoice {
    /// A switch already owns the unchanged default.
    Unchanged,
    /// The old choice ended without a known successor.
    Cleared,
    /// The removal owns the follow until its moves settle.
    Follow {
        /// The claim published with the mark.
        choice: Arc<DefaultChoice>,
        /// The new default, or none when an existing default stayed current.
        successor: Option<ProviderAccountId>,
    },
}

/// The registry row whose retained home was verified and published. The
/// account stays marked in the registry until provider withdrawal succeeds.
pub struct VerifiedRemoval<'a> {
    registry: &'a ProviderAccountRegistry,
    account_id: &'a ProviderAccountId,
    provider: ProviderId,
}

impl VerifiedRemoval<'_> {
    /// Delete this marked row and its usage after releasing the account.
    /// Fails if the marking write was superseded or the database refuses the write.
    pub async fn delete(self) -> Result<(), ProviderAccountRegistryError> {
        let account_id = self.account_id;
        let account_binding =
            || StatementBindings::Named(vec![text_binding("@account_id", account_id.as_str())]);
        self.registry
            .write(vec![
                WriteStatement {
                    sql: Cow::Borrowed(DELETE_MARKED_ACCOUNT_SQL),
                    bindings: account_binding(),
                    expected_row_count: Some(1),
                },
                release_account_sightings_statement(account_id),
            ])
            .await
            .map(drop)
    }
}

/// Why an account's removal failed; a refusal leaves the account registered as it was.
#[derive(Debug, thiserror::Error)]
pub enum ProviderAccountRemovalError {
    /// Sessions run on the account, so its removal was not begun.
    #[error("sessions are running on the provider account")]
    SessionsRunning(BoundedVec<SessionId, 1, { usize::MAX }>),
    /// Workflow runs have a step parked waiting on the account, so its removal was not begun.
    #[error("a workflow step is waiting on the provider account")]
    StepsWaiting(BoundedVec<WorkflowRunId, 1, { usize::MAX }>),
    /// The registry refused or failed the removal's writes.
    #[error(transparent)]
    Registry(#[from] ProviderAccountRegistryError),
    /// The account's sealed token could not be destroyed; its marked row is left for the start's
    /// sweep.
    #[error(transparent)]
    TokenCustody(#[from] TokenCustodyError),
    /// A driver's services could not be retired after the account was marked.
    #[error(transparent)]
    Driver(#[from] DriverError),
    /// A step after the write that marked the removal failed, so the marked row is left for the
    /// start's sweep, while the account that write made current keeps the mark.
    #[error("the provider account's removal did not finish")]
    Unfinished {
        /// What the marking write marked.
        marked: MarkedRemoval,
        /// The step's failure.
        #[source]
        cause: Box<ProviderAccountRemovalError>,
    },
}

/// Verify the minted account and exact stored path before acting on a token.
/// Fails on an alias even when the account's local folder is missing.
pub(in crate::account) fn require_token_owner(
    data: &Path,
    account: &ProviderAccountId,
    stored: &Path,
) -> Result<(), ProviderAccountRegistryError> {
    if !is_minted_id(account) || home_path(data, account).as_os_str() != stored.as_os_str() {
        return Err(ProviderAccountRegistryError::CredentialHome(
            io::ErrorKind::InvalidData.into(),
        ));
    }
    Ok(())
}

impl ProviderAccountRegistry {
    /// Removes the account reserved by `in_flight`, holding its home so no sign-in or renewal
    /// writes there meanwhile: refused while `live_turns` names a session on it, then its intent
    /// marked with its provider's next account made current. Publish the removal and its
    /// successor at this point, even if cleanup later fails. The publisher keeps the choice
    /// until the follow lands, so a concurrent login cannot take its place. Mark the retained home,
    /// stop the account's services and destroy its token before deleting its row,
    /// quota readings and usage turns. Its home stays untouched.
    /// Answers what it marked: the account's provider and the account made
    /// current. Fails with [`ProviderAccountRemovalError::SessionsRunning`],
    /// [`ProviderAccountRemovalError::StepsWaiting`] or [`ProviderAccountRegistryError::NotFound`]
    /// with nothing written, and with [`ProviderAccountRemovalError::Unfinished`], naming what it
    /// marked, when a later step fails, the marked row kept for the sweep.
    pub async fn remove_account(
        &self,
        in_flight: &InFlightGuard,
        live_turns: &dyn AccountLiveTurns,
        token_custody: &ProviderTokenCustody,
        drivers: &ProviderRegistry,
        home_lock: &AccountHomeLock,
        publish: impl FnOnce(&ProviderId, Option<&RegisteredAccount>, RemovalChoice),
    ) -> Result<MarkedRemoval, ProviderAccountRemovalError> {
        let account_id = in_flight.account_id();
        let _home = home_lock.hold(account_id.clone()).await;
        if let Some(sessions) = BoundedVec::new(live_turns.sessions_with_live_turns(account_id)) {
            return Err(ProviderAccountRemovalError::SessionsRunning(sessions));
        }
        // A previous sign-in may have published a new home before its row write
        // completed. Recover it while the same account lock still excludes renewals.
        let account = self.read(account_id.clone()).await?;
        let selected = self.recover_registered_home(&account).await?;
        let data = self.data_folder.clone();
        let descriptor = self.provider_descriptor(&account.provider);
        let id = account.account_id;
        // Missing entries need no provider authority. A replaced configuration
        // or store must be refused before hiding the row or deleting a token.
        run_on_blocking_thread(move || selected.presence(&data, &id, descriptor).map(drop))
            .await
            .map_err(ProviderAccountRegistryError::from)?;
        // The mark's guard refuses a step parked since the read, which the next read then names.
        let marked = loop {
            if let Some(runs) = BoundedVec::new(self.read_waiting_workflow_runs(account_id).await?)
            {
                return Err(ProviderAccountRemovalError::StepsWaiting(runs));
            }
            // Retire media only after the removal checks. Keep the publisher free while
            // the old call closes and records its duration against this registration.
            in_flight.before_credential_change().await?;
            let mut publication = self.publication().await;
            // Another switch may have moved the mark during the home checks. All changes
            // to an existing default share this hold.
            let was_current = self.read(account_id.clone()).await?.is_default;
            let marked = match self.mark_removal_intent(account_id).await {
                Err(ProviderAccountRegistryError::StepWaiting) => continue,
                // Only decoding the returned ids can fail after this write committed.
                Err(error @ ProviderAccountRegistryError::Query(_)) => {
                    let choice = if was_current {
                        drop(publication.choose(&account.provider));
                        RemovalChoice::Cleared
                    } else {
                        RemovalChoice::Unchanged
                    };
                    publish(&account.provider, None, choice);
                    publication.resync();
                    return Err(error.into());
                }
                other => other?,
            };
            let choice = if was_current {
                // Even the last removal supersedes older waiting moves. No successor means
                // no move, even if another account joins while cleanup runs.
                let choice = publication.choose(&marked.provider);
                match &marked.new_current {
                    Some(id) => RemovalChoice::Follow {
                        choice,
                        successor: Some(id.clone()),
                    },
                    None => RemovalChoice::Cleared,
                }
            } else if publication.automatic(&marked.provider).is_some() {
                RemovalChoice::Follow {
                    choice: publication.choose(&marked.provider),
                    successor: None,
                }
            } else {
                RemovalChoice::Unchanged
            };
            let successor = match &marked.new_current {
                Some(id) => self.read(id.clone()).await.map(Some),
                None => Ok(None),
            };
            publish(
                &marked.provider,
                successor.as_ref().ok().and_then(Option::as_ref),
                choice,
            );
            if let Err(error) = successor {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the account a removal made current could not be read"
                );
                publication.resync();
            }
            break marked;
        };
        if let Err(cause) = self
            .finish_marked_removal(account_id, token_custody, drivers)
            .await
        {
            return Err(ProviderAccountRemovalError::Unfinished {
                marked,
                cause: Box::new(cause),
            });
        }
        Ok(marked)
    }

    /// Completes a marked removal, including one recovered at startup. Keep the
    /// token and row while a provider could still be using the account.
    pub(crate) async fn finish_marked_removal(
        &self,
        account_id: &ProviderAccountId,
        token_custody: &ProviderTokenCustody,
        drivers: &ProviderRegistry,
    ) -> Result<(), ProviderAccountRemovalError> {
        let marked = self.record_marked_removal(account_id).await;
        let owner = marked.as_ref().ok().map(|row| &row.provider);
        let mut released = Ok(());
        // Clear caches and stop active work even when publishing the mark
        // failed. Only its verified owner can inspect retained services.
        for (_, driver) in drivers.drivers() {
            released = released.and(driver.forget_account(account_id, owner.cloned()).await);
        }
        let marked = marked?;
        released?;
        // A missing driver never confirmed withdrawal. Its installed command
        // and capabilities are irrelevant to the registered driver's cleanup.
        drivers
            .descriptor(&marked.provider)
            .map_err(DriverError::from)?;
        token_custody.destroy_token(account_id).await?;
        marked.delete().await?;
        Ok(())
    }

    // The workflow runs with a step parked waiting on `account_id`.
    async fn read_waiting_workflow_runs(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<Vec<WorkflowRunId>, ProviderAccountRegistryError> {
        let account_id = account_id.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut statement = connection.prepare_cached(&SELECT_WAITING_WORKFLOW_RUNS_SQL)?;
                let runs = statement
                    .query_map(
                        rusqlite::named_params! { "@account_id": account_id.as_str() },
                        |row| text_column(row, 0, |text| WorkflowRunId::new(&text)),
                    )?
                    .collect::<Result<_, _>>()?;
                Ok(runs)
            })
            .await
    }

    /// Every stored account id, split by removal intent. Reject the entire sweep
    /// if an unreadable or aliased row might still name a candidate's home.
    pub async fn read_account_ids_by_removal_intent(
        &self,
    ) -> Result<AccountIdsByRemovalIntent, ProviderAccountRegistryError> {
        let data = self.data_folder.clone();
        self.reads
            .read(ReadLength::Short, move |connection| {
                let mut ids = AccountIdsByRemovalIntent::default();
                let mut statement =
                    connection.prepare_cached(SELECT_ACCOUNT_REMOVAL_INTENTS_SQL)?;
                let mut rows = statement.query([])?;
                while let Some(row) = rows.next()? {
                    let account_id = text_column(row, 0, |text| {
                        ProviderAccountId::new(text).ok_or(StoredValueRefused("account id"))
                    })?;
                    let stored = row.get::<_, String>(2)?;
                    require_token_owner(&data, &account_id, Path::new(&stored))?;
                    if row.get::<_, bool>(1)? {
                        ids.marked.push(account_id);
                    } else {
                        ids.registered.push(account_id);
                    }
                }
                Ok(ids)
            })
            .await
    }

    /// Publish the retained configuration from a recorded removal intent.
    /// A repeated attempt must find the same provider, home and placements.
    /// Fails if the marked row is missing or its home cannot be verified.
    pub async fn record_marked_removal<'a>(
        &'a self,
        account_id: &'a ProviderAccountId,
    ) -> Result<VerifiedRemoval<'a>, ProviderAccountRegistryError> {
        let marked = account_id.clone();
        let (provider, home, places) = self
            .reads
            .read(ReadLength::Short, move |connection| {
                connection
                    .query_row(
                        SELECT_MARKED_ACCOUNT_SQL,
                        rusqlite::named_params! { "@account_id": marked.as_str() },
                        |row| {
                            let provider = text_column(row, 0, |text| {
                                ProviderId::new(text).ok_or(StoredValueRefused("provider id"))
                            })?;
                            let places = text_column(row, 3, |text| serde_json::from_str(&text))?;
                            Ok((provider, CredentialHome::from_row(row, 1, 2)?, places))
                        },
                    )
                    .optional()?
                    .ok_or(ProviderAccountRegistryError::NotFound)
            })
            .await?;
        let (data_folder, marked) = (self.data_folder.clone(), account_id.clone());
        let descriptor = self.provider_descriptor(&provider);
        let provider = run_on_blocking_thread(move || {
            mark_removed(&data_folder, &marked, &provider, descriptor, home, places)?;
            Ok::<_, io::Error>(provider)
        })
        .await
        .map_err(|failure| match failure {
            BlockingStepError::Step(error) => ProviderAccountRegistryError::RemovedMark(error),
            BlockingStepError::Ended(ended) => ProviderAccountRegistryError::TaskEnded(ended),
        })?;
        Ok(VerifiedRemoval {
            registry: self,
            account_id,
            provider,
        })
    }

    /// Marks `account_id` for removal, the first write of its removal: refused while a workflow
    /// step waits on the account. Where the provider is left with no current account, the same
    /// write makes its first account left current, in the order the registry lists them, so a
    /// provider with accounts always has one current; answers the account's provider and that
    /// account, `None` where none was made current or no account is left. Fails with
    /// [`ProviderAccountRegistryError::StepWaiting`] then, and with
    /// [`ProviderAccountRegistryError::NotFound`] for an account not registered or already
    /// marked; either way nothing is marked.
    pub async fn mark_removal_intent(
        &self,
        account_id: &ProviderAccountId,
    ) -> Result<MarkedRemoval, ProviderAccountRegistryError> {
        let bindings =
            StatementBindings::Named(vec![text_binding("@account_id", account_id.as_str())]);
        match self
            .observed_auth_modes
            .write_and_forget(
                &self.writer,
                account_id,
                vec![
                    WriteStatement {
                        sql: Cow::Borrowed(WAITING_STEP_GUARD_SQL.as_str()),
                        bindings: bindings.clone(),
                        expected_row_count: Some(0),
                    },
                    WriteStatement {
                        sql: Cow::Borrowed(MARK_REMOVAL_INTENT_SQL.as_str()),
                        bindings: bindings.clone(),
                        expected_row_count: Some(1),
                    },
                    // One account or none is made current.
                    WriteStatement {
                        sql: Cow::Borrowed(MAKE_NEW_CURRENT_SQL.as_str()),
                        bindings,
                        expected_row_count: None,
                    },
                ],
            )
            .await
        {
            Ok(results) => {
                // The marking write matched one row, which answers its provider.
                let marked = results
                    .get(1)
                    .and_then(|marked| marked.rows.first())
                    .expect("the marking write matched one row, which it returns");
                let provider = returned_parsed(marked, 0, |text| {
                    ProviderId::new(text.to_owned()).ok_or(StoredValueRefused("provider id"))
                })?;
                let new_current = results
                    .last()
                    .and_then(|made_current| made_current.rows.first())
                    .map(|row| {
                        returned_parsed(row, 0, |text| {
                            ProviderAccountId::new(text.to_owned())
                                .ok_or(StoredValueRefused("account id"))
                        })
                    })
                    .transpose()?;
                Ok(MarkedRemoval {
                    provider,
                    new_current,
                })
            }
            Err(error) if error.refused_statement_index() == Some(0) => {
                Err(ProviderAccountRegistryError::StepWaiting)
            }
            Err(error) => Err(refusal_or_failure(error)),
        }
    }
}

impl From<ProviderAccountRemovalError> for HandlerError {
    /// Running sessions and waiting steps refuse `provider.account.inUse` naming the sessions or
    /// the workflow runs; a registry or custody failure answers as its own.
    fn from(error: ProviderAccountRemovalError) -> Self {
        match error {
            ProviderAccountRemovalError::SessionsRunning(session_ids) => Self::Refused(
                DomainError::new(
                    "Sessions are running on the provider account",
                    RefusalCode::ProviderAccountInUse,
                )
                .with_detail(ProviderAccountInUseDetails::Sessions { session_ids }),
            ),
            ProviderAccountRemovalError::StepsWaiting(workflow_run_ids) => Self::Refused(
                DomainError::new(
                    "A workflow step is waiting on the provider account",
                    RefusalCode::ProviderAccountInUse,
                )
                .with_detail(ProviderAccountInUseDetails::WaitingSteps { workflow_run_ids }),
            ),
            ProviderAccountRemovalError::Driver(failure) => failure.into(),
            ProviderAccountRemovalError::Registry(failure) => failure.into(),
            ProviderAccountRemovalError::TokenCustody(failure) => failure.into(),
            ProviderAccountRemovalError::Unfinished { cause, .. } => (*cause).into(),
        }
    }
}

#[cfg(test)]
mod tests;
