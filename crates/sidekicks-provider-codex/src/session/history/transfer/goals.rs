//! Copy a materialized goal the same way Codex inherits it on fork. Setting a goal
//! through thread/goal/set instead would reset usage and could start a paid turn.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension as _, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::transfer::{NativeCapture, NativeStage, PreparedHistory};
use sidekicks_workspace::wsl::placed_path;
use uuid::Uuid;

use super::{Thread, database, invalid};
use crate::app_server_protocol::THREAD_GOAL_GET_METHOD;
use crate::config_read::{read_codex_config, read_codex_requirements};
use crate::goals::{HeldGoal, StoredGoal, files, stored_goal};
use crate::lifecycle::{CodexDriver, internal};
use crate::service::supervisor::CodexService;
use crate::transport::connection::CodexAppServerConnection;

const DATABASE: &str = "goals_1.sqlite";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Goal {
    goal_id: String,
    objective: String,
    status: String,
    token_budget: Option<i64>,
    tokens_used: i64,
    time_used_seconds: i64,
    created_at_ms: i64,
    updated_at_ms: i64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Portable {
    goal: Goal,
    body: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Proof {
    pub turns: String,
    pub goal: Option<Goal>,
}

pub(super) async fn home(
    driver: &CodexDriver,
    service: &CodexService,
    connection: &CodexAppServerConnection,
) -> Result<PathBuf, DriverError> {
    #[derive(Deserialize)]
    struct Config {
        #[serde(alias = "sqliteHome")]
        sqlite_home: Option<String>,
    }
    let managed = read_codex_requirements::<Config>(connection)
        .await?
        .and_then(|config| config.sqlite_home);
    let configured = read_codex_config::<Config>(connection, None, false)
        .await?
        .config
        .sqlite_home;
    let guest = service.dependencies().guest.as_ref();
    let selected = managed.or(configured).or_else(|| {
        if guest.is_some() {
            return None;
        }
        let login = driver.registry.personal_login()?.snapshot();
        PathRules::NATIVE
            .environment_value(&login, "CODEX_SQLITE_HOME")
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    });
    let Some(selected) = selected else {
        return Ok(service.home().codex_home.clone());
    };
    let path = if selected.starts_with("file:") {
        let uri = url::Url::parse(&selected).map_err(internal)?;
        if uri.query().is_some() || uri.fragment().is_some() {
            return Err(internal(invalid()));
        }
        if guest.is_some() && uri.host_str().is_none() {
            PathBuf::from(
                percent_encoding::percent_decode_str(uri.path())
                    .decode_utf8()
                    .map_err(internal)?
                    .as_ref(),
            )
        } else {
            uri.to_file_path().map_err(|()| internal(invalid()))?
        }
    } else {
        PathBuf::from(selected)
    };
    let rules = if guest.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    };
    if !path.to_str().is_some_and(|text| rules.is_absolute(text)) {
        return Err(internal(invalid()));
    }
    Ok(match guest {
        Some(guest) => guest.host_path(&path),
        None => path,
    })
}

impl Goal {
    fn read(db: &Connection, id: &str) -> io::Result<Option<Self>> {
        db.query_row(
            "SELECT CASE WHEN length(CAST(goal_id AS BLOB)) <= 512 THEN goal_id END,
             CASE WHEN length(CAST(objective AS BLOB)) <= ? THEN objective END,
             CASE WHEN length(CAST(status AS BLOB)) <= 32 THEN status END,
             token_budget, tokens_used, time_used_seconds, created_at_ms, updated_at_ms
             FROM thread_goals WHERE thread_id = ?",
            params![files::OBJECTIVE_LIMIT * 4, id],
            |row| {
                Ok(Self {
                    goal_id: row.get(0)?,
                    objective: row.get(1)?,
                    status: row.get(2)?,
                    token_budget: row.get(3)?,
                    tokens_used: row.get(4)?,
                    time_used_seconds: row.get(5)?,
                    created_at_ms: row.get(6)?,
                    updated_at_ms: row.get(7)?,
                })
            },
        )
        .optional()
        .map_err(io::Error::other)
    }

    fn projected(&self, id: &str) -> io::Result<HeldGoal> {
        for timestamp in [self.created_at_ms, self.updated_at_ms] {
            jiff::Timestamp::from_millisecond(timestamp).map_err(io::Error::other)?;
        }
        if self.goal_id.is_empty()
            || self.goal_id.len() > 512
            || self.objective.trim().is_empty()
            || self.objective.chars().count() > files::OBJECTIVE_LIMIT
        {
            return Err(invalid());
        }
        let status = match self.status.as_str() {
            "usage_limited" => "usageLimited",
            "budget_limited" => "budgetLimited",
            status @ ("active" | "paused" | "blocked" | "complete") => status,
            _ => return Err(invalid()),
        };
        HeldGoal::read(
            &json!({
                "threadId": id, "objective": self.objective, "status": status,
                "tokenBudget": self.token_budget, "tokensUsed": self.tokens_used,
                "timeUsedSeconds": self.time_used_seconds,
                "createdAt": self.created_at_ms.div_euclid(1000),
                "updatedAt": self.updated_at_ms.div_euclid(1000),
            }),
            id,
        )
        .ok_or_else(invalid)
    }

    pub(super) fn attach(
        &self,
        home: &Path,
        capture: &mut NativeCapture<'_>,
        meta: &mut Value,
    ) -> io::Result<()> {
        let placed = placed_path(home).map_err(io::Error::other)?;
        let mut goal = serde_json::to_value(self)?;
        let mut body = None;
        if let Some(id) = files::directory(&self.objective, rules(&placed), placed.path.as_str()) {
            let file = capture.open(
                &home
                    .join(files::ATTACHMENTS)
                    .join(id)
                    .join(files::FILE_NAME),
            )?;
            let mut text = String::new();
            file.reader()
                .take(MAX_MESSAGE_BYTES as u64 + 1)
                .read_to_string(&mut text)?;
            file.verify()?;
            if text.len() > MAX_MESSAGE_BYTES || text.trim().is_empty() {
                return Err(invalid());
            }
            // Only the destination chooses the new file's location.
            goal["objective"] = json!("");
            body = Some(text);
        }
        meta["transfer_goal"] = json!({"goal":goal, "body":body});
        Ok(())
    }

    fn insert(&self, db: &Connection, id: &str) -> io::Result<()> {
        self.projected(id)?;
        db.execute(
            "INSERT INTO thread_goals (thread_id, goal_id, objective, status, token_budget,
             tokens_used, time_used_seconds, created_at_ms, updated_at_ms)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                id,
                self.goal_id,
                self.objective,
                self.status,
                self.token_budget,
                self.tokens_used,
                self.time_used_seconds,
                self.created_at_ms,
                self.updated_at_ms
            ],
        )
        .map_err(io::Error::other)?;
        db.execute(
            "INSERT INTO thread_goal_continuation_deferrals (thread_id) VALUES (?)",
            [id],
        )
        .map_err(io::Error::other)?;
        Ok(())
    }
}

fn rules(home: &PlacedPath) -> PathRules {
    if home.place.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    }
}

pub(super) fn read(home: &Path, files: &mut [(Thread, PathBuf)]) -> io::Result<()> {
    let relative = Path::new(DATABASE);
    match sidekicks_platforms::entry_identity(&home.join(relative)) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    database::access(home, relative, false, |db| {
        let transaction = db.transaction().map_err(io::Error::other)?;
        for (thread, _) in files {
            thread.goal = Goal::read(&transaction, &thread.id.to_string())?;
        }
        transaction.commit().map_err(io::Error::other)
    })
}

pub(super) async fn check(
    connection: &CodexAppServerConnection,
    id: &str,
    goal: Option<&Goal>,
) -> Result<(), DriverError> {
    let expected = goal
        .map(|goal| goal.projected(id))
        .transpose()
        .map_err(internal)?;
    match stored_goal(connection, id).await {
        Ok(StoredGoal::Enabled(current)) if current != expected => Err(internal(invalid())),
        Ok(_) => Ok(()),
        Err(error)
            if expected.is_none() && error.unsupported_method() == Some(THREAD_GOAL_GET_METHOD) =>
        {
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

pub(super) fn prepare(
    root: &NativeStage,
    prepared: &mut PreparedHistory,
    id: Uuid,
    turns: &str,
    value: Value,
) -> io::Result<()> {
    let mut goal = None;
    if !value.is_null() {
        let mut portable: Portable = serde_json::from_value(value)?;
        let home = &prepared.home;
        let rules = rules(home);
        if let Some(body) = portable.body {
            if body.len() > MAX_MESSAGE_BYTES
                || body.trim().is_empty()
                || !portable.goal.objective.is_empty()
            {
                return Err(invalid());
            }
            let folder = rules.join(
                &rules.join(home.path.as_str(), files::ATTACHMENTS),
                &id.to_string(),
            );
            portable.goal.objective = files::reference(&rules.join(&folder, files::FILE_NAME))
                .map_err(io::Error::other)?;
            let relative = Path::new(files::ATTACHMENTS)
                .join(id.to_string())
                .join(files::FILE_NAME);
            prepared.stage(root, relative, |writer| writer.write_all(body.as_bytes()))?;
        } else if files::directory(&portable.goal.objective, rules, home.path.as_str()).is_some() {
            return Err(invalid());
        }
        portable.goal.projected(&id.to_string())?;
        goal = Some(portable.goal);
    }
    let proof = Proof {
        turns: turns.to_owned(),
        goal,
    };
    if prepared
        .replay
        .insert(id.to_string(), serde_json::to_string(&proof)?)
        .is_some()
    {
        return Err(invalid());
    }
    Ok(())
}

// Exercise the real native schema before handover, then roll back. Activation
// never overwrites a conflicting goal, including on a retry after a lost receipt.
pub(super) fn publish(
    root: &NativeStage,
    home: &Path,
    prepared: &PreparedHistory,
    activate: bool,
) -> io::Result<()> {
    let mut goals = Vec::new();
    for (id, proof) in &prepared.replay {
        if let Some(goal) = serde_json::from_str::<Proof>(proof)?.goal {
            goals.push((id, goal));
        }
    }
    if goals.is_empty() {
        return Ok(());
    }
    database::access(home, Path::new(DATABASE), true, |db| {
        let transaction = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(io::Error::other)?;
        for (id, goal) in goals {
            root.check_cancel()?;
            match Goal::read(&transaction, id)? {
                None => goal.insert(&transaction, id)?,
                Some(current) if activate && current == goal => {}
                Some(_) => return Err(io::ErrorKind::AlreadyExists.into()),
            }
            let deferred: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM thread_goal_continuation_deferrals WHERE thread_id=?)",
                [id], |row| row.get(0),
            ).map_err(io::Error::other)?;
            if !deferred || Goal::read(&transaction, id)?.as_ref() != Some(&goal) {
                return Err(invalid());
            }
        }
        if activate {
            transaction.commit()
        } else {
            transaction.rollback()
        }
        .map_err(io::Error::other)
    })
}
