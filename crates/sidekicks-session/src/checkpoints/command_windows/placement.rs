//! Choose the command's capture and trigger scope in one session snapshot.

use rusqlite::Connection;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::restore::SnapshotId;
use sidekicks_provider::port::command_capture::CommandWindowRefusal;
use sidekicks_workflow::runs::ownership::command_placement;
use sidekicks_workspace::git::turn_snapshot::retention::RunContextKey;

use super::{WindowFailure, operations};
use crate::checkpoints::store::newest_checkpoint;
use crate::run::checkout::{RunCheckout, checkout_owner, read_command_checkout, uses_checkout};

/// Where a window's command runs, or why no window opens.
pub(super) enum WindowPlace {
    Found {
        main_checkout: Option<operations::CheckoutPaths>,
        run_id: RunId,
        checkpoint_id: SnapshotId,
        checkout: Box<RunCheckout>,
        can_compare: bool,
    },
    Trigger {
        run_id: RunId,
        place: Option<Place>,
    },
    Refused(CommandWindowRefusal),
}

/// Select the caller's checkout and the newest checkpoint independently. A workflow
/// caller can still own a file trigger when either is missing.
pub(super) fn read_window_place(
    reader: &Connection,
    session_id: SessionId,
    apart_run: Option<RunId>,
    executing: Option<RunId>,
    identified: bool,
) -> Result<WindowPlace, WindowFailure> {
    let snapshot = reader.unchecked_transaction()?;
    // A provider needs a receipt even without an undo image, but only a workflow
    // can own a trigger chain. Keep ordinary refusals for other callers.
    let without_capture = |fallback: Option<RunId>, reason| {
        if let Some(run_id) = executing.or(apart_run).or(fallback)
            && let Some(owner) = command_placement(reader, session_id, run_id.into())?
        {
            return Ok(WindowPlace::Trigger {
                run_id,
                place: owner.place,
            });
        }
        Ok(WindowPlace::Refused(reason))
    };
    let Some(newest) = newest_checkpoint(reader, session_id)? else {
        return without_capture(None, CommandWindowRefusal::NoCheckpoint);
    };
    let checkpoint = newest.checkpoint;
    let recorded = apart_run.unwrap_or(checkpoint.run_id);
    let mut run_id = recorded;
    // A shared shell can name its caller while a different run owns the
    // newest checkpoint. Only native helpers inherit the lead's checkout.
    if apart_run.is_none()
        && let Some(caller) = executing.filter(|caller| *caller != run_id)
        && command_placement(reader, session_id, caller.into())?.is_some()
    {
        run_id = checkout_owner(reader, caller, Some(run_id))?.map_or(caller, |(owner, _)| owner);
    }
    let Some(checkout) = read_command_checkout(reader, session_id, RunContextKey::from(run_id))?
    else {
        return without_capture(Some(run_id), CommandWindowRefusal::NoCheckout);
    };
    // Recovery reads the recorded run from the window and checkpoint. A separate
    // caller's checkout keeps the undo images without authorizing automatic recovery.
    let can_compare = identified
        && recorded == run_id
        && executing.is_some_and(|caller| {
            uses_checkout(reader, caller, run_id, &checkout)
                .inspect_err(|error| {
                    tracing::warn!(
                        %session_id,
                        error = error as &(dyn std::error::Error + 'static),
                        "could not verify the caller's checkout"
                    );
                })
                .unwrap_or(false)
        });
    let main_checkout = operations::main_checkout(reader, session_id, &checkout);
    snapshot.commit()?;
    Ok(WindowPlace::Found {
        main_checkout,
        run_id,
        checkpoint_id: checkpoint.checkpoint_id,
        checkout: Box::new(checkout),
        can_compare,
    })
}
