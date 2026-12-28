//! Restoring a helper's before-shadow publishes a new file. Keep the preceding
//! command's own clone for the next Undo and change only its expected live facts.

use rusqlite::{Connection, OptionalExtension as _, named_params};
use serde::{Deserialize, Serialize};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::FileFacts;
use sidekicks_store::database::statement::{
    StatementBindings, WriteStatement, json_list_binding, text_binding,
};
use sidekicks_store::database::stored_column::{StoredJsonFault, safe_int_column, text_column};

use super::shadows::Shadow;
use super::{CommandWindowId, snapshot_id};
use crate::checkpoints::after_images::{AfterImage, RecordedImage};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Predecessor {
    checkpoint: SnapshotId,
    sequence: SafeInt<0>,
    window: CommandWindowId,
    original: String,
    pub(super) mode: u32,
}

#[derive(Serialize)]
pub(super) struct Reinstated {
    pub(super) previous: Box<Predecessor>,
    pub(super) path: FilesystemPath,
    pub(super) facts: FileFacts,
}

impl Predecessor {
    // Resolve the immediate predecessor before filtering by owner or kind. An
    // intervening write must never allow a match further back in the history.
    pub(super) fn read(
        reader: &Connection,
        checkpoint: &SnapshotId,
        sequence: SafeInt<0>,
        shadow: &Shadow,
    ) -> rusqlite::Result<Option<Box<Self>>> {
        let Some(before) = shadow.facts.filter(|facts| facts.link_count == 1) else {
            return Ok(None);
        };
        let row = reader
            .prepare_cached(
                "SELECT prior.checkpoint_id, prior.sequence, prior.window_id, prior.after_image
               FROM checkpoint_versions AS first
               JOIN checkpoint_versions AS prior ON prior.rowid = (
                   SELECT max(v.rowid) FROM checkpoint_versions AS v
                   JOIN session_checkpoints AS c ON c.checkpoint_id = v.checkpoint_id
                   JOIN sessions AS owner ON owner.id = c.session_id
                  WHERE v.path = first.path AND v.rowid < first.rowid
                    AND owner.place IS (SELECT place FROM sessions WHERE id = @session))
               JOIN session_checkpoints AS point ON point.checkpoint_id = prior.checkpoint_id
               JOIN checkpoint_window_shadows AS held ON held.window_id = prior.window_id
                AND held.shadow_id = prior.after_image ->> '$.image.Large.shadow'
              WHERE first.checkpoint_id = @point AND first.sequence = @sequence
                AND first.shadow_id = @shadow AND first.path = @path
                AND point.session_id = @session AND prior.move_origin IS NULL
                AND prior.parent_real_path = first.parent_real_path
                AND (prior.after_image ->> '$.checkout.lineage_id')
                    = (first.after_image ->> '$.checkout.lineage_id')",
            )?
            .query_row(
                named_params! {
                    "@session": shadow.session_id.text().as_str(),
                    "@point": checkpoint.as_str(),
                    "@sequence": i64::from(sequence),
                    "@shadow": shadow.shadow_id.text().as_str(),
                    "@path": shadow.path.as_str(),
                },
                |row| {
                    let (original, recorded) = text_column(row, 3, |text| {
                        serde_json::from_str::<RecordedImage>(&text)
                            .map(|image| (text, image))
                            .map_err(StoredJsonFault::from)
                    })?;
                    let AfterImage::Large {
                        facts,
                        mode,
                        shadow: Some(_),
                    } = recorded.image
                    else {
                        return Ok(None);
                    };
                    // Two takes can have distinct clone IDs. Matching source facts
                    // cannot stand in for the later comparison with the prior clone.
                    if facts != before {
                        return Ok(None);
                    }
                    Ok(Some(Box::new(Self {
                        checkpoint: text_column(row, 0, snapshot_id)?,
                        sequence: safe_int_column(row, 1)?,
                        window: text_column(row, 2, |text| CommandWindowId::parse(&text))?,
                        original,
                        mode,
                    })))
                },
            )
            .optional()?;
        Ok(row.flatten())
    }
}

// Run after retiring the selected helper versions in the same receipt. A newer
// writer, an unsettled move or a changed result leaves the old evidence alone.
pub(super) fn reinstate(session: SessionId, updates: &[Reinstated]) -> WriteStatement {
    WriteStatement {
        sql: "UPDATE checkpoint_versions AS prior
                 SET after_image = json_replace(prior.after_image, '$.image.Large.facts',
                                                json(saved.value ->> '$.facts'))
                FROM json_each(@updates) AS saved
               WHERE prior.checkpoint_id = saved.value ->> '$.previous.checkpoint'
                 AND prior.sequence = saved.value ->> '$.previous.sequence'
                 AND prior.window_id = saved.value ->> '$.previous.window'
                 AND prior.after_image = saved.value ->> '$.previous.original'
                 AND prior.path = saved.value ->> '$.path' AND prior.move_origin IS NULL
                 AND EXISTS (SELECT 1 FROM session_checkpoints AS point
                              WHERE point.checkpoint_id = prior.checkpoint_id
                                AND point.session_id = @session)
                 AND NOT EXISTS (
                     SELECT 1 FROM checkpoint_versions AS v
                     JOIN session_checkpoints AS c ON c.checkpoint_id = v.checkpoint_id
                     JOIN sessions AS owner ON owner.id = c.session_id
                    WHERE v.path = prior.path AND v.rowid > prior.rowid
                      AND owner.place IS (SELECT place FROM sessions WHERE id = @session))"
            .into(),
        bindings: StatementBindings::Named(vec![
            text_binding("@session", session.text().as_str()),
            json_list_binding("@updates", &updates),
        ]),
        expected_row_count: None,
    }
}
