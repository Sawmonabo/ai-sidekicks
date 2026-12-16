//! Reads of the cloud projection. A task not yet listed supplies its submission to the poll,
//! but has no state to show.

use std::sync::{Arc, LazyLock};

use rusqlite::{OptionalExtension as _, Row};
use serde::de::DeserializeOwned;
use sidekicks_contracts::cloud::{
    CloudEnvironmentLabel, CloudEnvironmentListResponse, CloudTaskId, CloudTaskSubmission,
    CloudTaskSubscribeFrame, CloudWork,
};
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::{
    DatabaseReadError, DatabaseReadPool, ReadLength,
};
use sidekicks_store::database::stored_column::{closed_word, text_column};
use sidekicks_workspace::project::records::session_project_sql;

static PROJECT_LABEL: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT c.environment FROM cloud_tasks c WHERE c.environment IS NOT NULL
           AND {} = {} ORDER BY c.submitted_at DESC, c.message_id DESC LIMIT 1",
        session_project_sql("c.session_id"),
        session_project_sql("?"),
    )
});

/// The database reads needed by a cloud call.
#[derive(Clone)]
pub struct CloudStore {
    /// The daemon's read pool.
    pub reads: Arc<DatabaseReadPool>,
}

/// A failed projection read.
#[derive(Debug, thiserror::Error)]
pub enum CloudReadError {
    /// No connection could be obtained.
    #[error(transparent)]
    Pool(#[from] DatabaseReadError),
    /// A stored task could not be read.
    #[error("the session's cloud work could not be read")]
    Database(#[from] rusqlite::Error),
}

/// A task's account and the work to show, absent before the first report.
pub struct StoredTask {
    /// The account at submission, even after the lead switches.
    pub account: ProviderAccountId,
    /// The latest report.
    pub work: Option<CloudWork>,
}

/// The key of a single cloud list call.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct PollGroup {
    /// The submitting account.
    pub account: ProviderAccountId,
    /// Only tasks in this environment are requested together.
    pub environment: CloudEnvironmentLabel,
}

/// The tasks still waiting for a report or a result.
pub struct PendingTask {
    /// The provider's task id.
    pub id: CloudTaskId,
    /// Where to append the result.
    pub session_id: SessionId,
    /// The details required by the first and subsequent reports.
    pub submission: CloudTaskSubmission,
    /// Whether no state has been seen yet.
    pub unlisted: bool,
}

impl CloudStore {
    /// The task and its account, or none for an unknown id. Fails on a database read error.
    pub async fn task(&self, id: CloudTaskId) -> Result<Option<StoredTask>, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader
                    .prepare_cached("SELECT account_id, work FROM cloud_tasks WHERE task_id = ?")?
                    .query_row([id.as_str()], |row| {
                        Ok(StoredTask {
                            account: text_column(row, 0, closed_word)?,
                            work: sidekicks_store::database::stored_column::optional_text_column(
                                row,
                                1,
                                |text| serde_json::from_str(&text),
                            )?,
                        })
                    })
                    .optional()?)
            })
            .await
    }

    /// The complete reported set in send order. Fails on a database read error.
    pub async fn frame(
        &self,
        session_id: SessionId,
    ) -> Result<CloudTaskSubscribeFrame, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let tasks = reader
                    .prepare_cached(
                        "SELECT work FROM cloud_tasks
                    WHERE session_id = ? AND work IS NOT NULL ORDER BY submitted_at, message_id",
                    )?
                    .query_map([session_id.text().as_str()], |row| json_column(row, 0))?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(CloudTaskSubscribeFrame { session_id, tasks })
            })
            .await
    }

    /// The last label of this project and the labels on the current account. Fails on a read error.
    pub async fn labels(
        &self,
        session: SessionId,
        account: ProviderAccountId,
    ) -> Result<CloudEnvironmentListResponse, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                let project_label = reader
                    .prepare_cached(&PROJECT_LABEL)?
                    .query_row([session.text().as_str()], |row| {
                        text_column(row, 0, CloudEnvironmentLabel::new)
                    })
                    .optional()?;
                let labels = reader
                    .prepare_cached(
                        "SELECT DISTINCT environment FROM cloud_tasks
                WHERE account_id = ? AND environment IS NOT NULL ORDER BY environment",
                    )?
                    .query_map([account.as_str()], |row| {
                        text_column(row, 0, CloudEnvironmentLabel::new)
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(CloudEnvironmentListResponse {
                    project_label,
                    labels,
                })
            })
            .await
    }

    /// The poll jobs to resume at startup. Fails when the projection cannot be read.
    pub async fn groups(&self) -> Result<Vec<PollGroup>, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader
                    .prepare_cached(
                        "SELECT DISTINCT account_id, environment FROM cloud_tasks
                WHERE (state IS NULL OR state = 'pending') AND environment IS NOT NULL",
                    )?
                    .query_map([], |row| {
                        Ok(PollGroup {
                            account: text_column(row, 0, closed_word)?,
                            environment: text_column(row, 1, CloudEnvironmentLabel::new)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
    }

    /// Tasks requiring a list on this tick. Fails when the projection cannot be read.
    pub async fn pending(&self, group: PollGroup) -> Result<Vec<PendingTask>, CloudReadError> {
        self.reads
            .read(ReadLength::Short, move |reader| {
                Ok(reader
                    .prepare_cached(
                        "SELECT task_id, session_id, work IS NULL,
                  coalesce(submission, json_remove(work, '$.state', '$.bringBack', '$.taskId',
                     '$.sessionId', '$.kind'))
                FROM cloud_tasks WHERE account_id = ? AND environment = ?
                 AND (state IS NULL OR state = 'pending')",
                    )?
                    .query_map(
                        [group.account.as_str(), group.environment.as_str()],
                        |row| {
                            Ok(PendingTask {
                                id: text_column(row, 0, closed_word)?,
                                session_id: text_column(row, 1, |text| SessionId::new(&text))?,
                                unlisted: row.get(2)?,
                                submission: json_column(row, 3)?,
                            })
                        },
                    )?
                    .collect::<rusqlite::Result<_>>()?)
            })
            .await
    }
}

fn json_column<T: DeserializeOwned>(row: &Row<'_>, index: usize) -> rusqlite::Result<T> {
    text_column(row, index, |text| serde_json::from_str(&text))
}
