//! Reading a plan's Markdown from its manifest. The copy in a hand-off destination survives
//! the planning session and can outlive the hand-off that authorized it.

use std::sync::LazyLock;

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::methods::SessionState;
use sidekicks_session::create::hand_off::seed_not_admitted_sql;
use sidekicks_store::database::connection::read_pool::{DatabaseReadPool, ReadLength};
use sidekicks_store::database::stored_column::{safe_int_column, text_column};

use super::service::PlanError;
use crate::payload_store::ContentHash;
use crate::publish::ArtifactPublishService;

// A withdrawal can lose to admission. Only then does reactivation keep the seed.
// A live hand-off with no matching manifest fails the read at the missing id.
static SEED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT m.id, m.content_hash, m.size_bytes FROM session_hand_offs AS h
         JOIN sessions AS s ON s.id = h.session_id AND s.state = '{active}'
         LEFT JOIN artifact_manifests AS m
           ON m.session_id = h.session_id AND m.plan_id = h.plan_id AND m.run_id IS NULL
           AND json_extract(m.metadata, '$.sourceSessionId') = h.planning_session_id
         WHERE h.session_id = ?1 AND (h.end_requested = 0 OR NOT ({unadmitted}))",
        active = <&'static str>::from(SessionState::Active),
        unadmitted = seed_not_admitted_sql("h"),
    )
});

/// Reads a current destination's own seed. A withdrawal or purge during the file read
/// withholds the answer. A store error while the seed still stands fails the read.
pub(super) async fn read_seed(
    reads: &DatabaseReadPool,
    publisher: &ArtifactPublishService,
    session_id: SessionId,
) -> Result<Option<String>, PlanError> {
    let current = || {
        reads.read(ReadLength::Short, move |reader| {
            let seed = reader
                .prepare_cached(&SEED)?
                .query_one([session_id.text().as_str()], |row| {
                    Ok((
                        text_column(row, 0, |id| ArtifactId::new(&id))?,
                        text_column(row, 1, ContentHash::from_stored)?,
                        safe_int_column::<0>(row, 2)?,
                    ))
                })
                .optional()?;
            Ok::<_, PlanError>(seed)
        })
    };
    let Some(seed) = current().await? else {
        return Ok(None);
    };
    let (_, hash, size) = &seed;
    let text = publisher.payload_store().read_text(hash, *size).await;
    // The file can outlive a withdrawal. Recheck the destination and manifest after I/O,
    // without holding a database connection while reading the file.
    if current().await?.as_ref() != Some(&seed) {
        return Ok(None);
    }
    Ok(Some(text?))
}
