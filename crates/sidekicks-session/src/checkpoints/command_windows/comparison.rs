//! A command's words alone cannot establish that the checkout was left unchanged.

use rusqlite::OptionalExtension as _;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_store::database::connection::read_pool::ReadLength;

use super::{CommandWindows, WindowFailure, WindowPlace, read_window_place};

impl CommandWindows {
    /// Checks the current tree and HEAD against the last command's capture. An unavailable or
    /// incomplete comparison leaves the command for the person to reconcile.
    pub async fn unchanged_since_capture(&self, session_id: SessionId) -> bool {
        let evidence = self
            .recorder
            .pool
            .read(ReadLength::Short, move |reader| {
                let WindowPlace::Found { checkout, .. } =
                    read_window_place(reader, session_id, None)?
                else {
                    return Ok::<_, WindowFailure>(None);
                };
                let baseline = reader
                    .prepare_cached(
                        "SELECT tree_before, head_before FROM checkpoint_commands
                 JOIN session_checkpoints USING (checkpoint_id)
                 WHERE session_id = ? ORDER BY started_at DESC, window_id DESC LIMIT 1",
                    )?
                    .query_row([session_id.text().as_str()], |row| {
                        Ok((
                            row.get::<_, Option<String>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                        ))
                    })
                    .optional()?;
                Ok(baseline.and_then(|(tree, head)| Some((checkout, tree?, head))))
            })
            .await;
        let (checkout, tree, head) = match evidence {
            Ok(Some(evidence)) => evidence,
            Ok(None) => return false,
            Err(error) => {
                tracing::warn!(%session_id,%error,"the last command capture could not be read");
                return false;
            }
        };
        let input = self.recorder.capture_input(session_id, &checkout);
        // The capture service reports the failure with its phase.
        let Ok(now) = self
            .recorder
            .captures
            .capture_before(checkout.place.as_ref(), &input)
            .await
        else {
            return false;
        };
        now.tree.as_str() == tree
            && now
                .head
                .as_ref()
                .map(sidekicks_contracts::repo::git_reads::GitObjectId::as_str)
                == head.as_deref()
            && now.large_files.is_empty()
            && now.unread_paths.is_empty()
            && now.skipped_embedded_repositories.is_empty()
    }
}
