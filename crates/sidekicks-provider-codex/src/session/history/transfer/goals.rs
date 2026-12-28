//! Copy a materialized goal the same way Codex inherits it on fork. Setting a goal
//! through thread/goal/set instead would reset usage and could start a paid turn.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::place::PlacedPath;
use sidekicks_platforms::PathRules;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::import::transfer::{NativeCapture, NativeStage, PreparedHistory};
use sidekicks_workspace::wsl::placed_path;
use uuid::Uuid;

use super::{Proof, Thread, invalid};
use crate::app_server_protocol::THREAD_GOAL_GET_METHOD;
pub(super) use crate::goals::storage::Goal;
use crate::goals::storage::{DATABASE, deferred};
use crate::goals::{StoredGoal, files, stored_goal};
use crate::lifecycle::internal;
use crate::service::sqlite;
use crate::transport::connection::CodexAppServerConnection;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Portable {
    goal: Goal,
    body: Option<String>,
}

impl Goal {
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
}

fn rules(home: &PlacedPath) -> PathRules {
    if home.place.is_some() {
        PathRules::Posix
    } else {
        PathRules::NATIVE
    }
}

pub(super) fn read(
    root: &NativeStage,
    home: &Path,
    files: &mut [(Thread, PathBuf)],
) -> io::Result<()> {
    let relative = Path::new(DATABASE);
    match sidekicks_platforms::entry_identity(&home.join(relative)) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    }
    sqlite::access(home, relative, false, |db| {
        let transaction = db.transaction().map_err(io::Error::other)?;
        for (thread, _) in files {
            root.check_cancel()?;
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
    value: Value,
) -> io::Result<Option<Goal>> {
    if value.is_null() {
        return Ok(None);
    }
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
        portable.goal.objective =
            files::reference(&rules.join(&folder, files::FILE_NAME)).map_err(io::Error::other)?;
        let relative = Path::new(files::ATTACHMENTS)
            .join(id.to_string())
            .join(files::FILE_NAME);
        prepared.stage(root, relative, |writer| writer.write_all(body.as_bytes()))?;
    } else if files::directory(&portable.goal.objective, rules, home.path.as_str()).is_some() {
        return Err(invalid());
    }
    portable.goal.projected(&id.to_string())?;
    Ok(Some(portable.goal))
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
    sqlite::access(home, Path::new(DATABASE), true, |db| {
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
            if !deferred(&transaction, id)? || Goal::read(&transaction, id)?.as_ref() != Some(&goal)
            {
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
