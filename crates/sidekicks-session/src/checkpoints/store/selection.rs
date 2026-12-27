//! Shared selection predicates for a restore, including its preview and retry.

// The checkpoints, as `checkpoints`, an undo to the point at run `@runId`'s `@epoch` and
// `@position` takes, as its rollback cuts them: the point's run from that run position on, and the
// later lead runs `@laterRunIds`, a JSON array, each whole. Read on the checkpoints' run position
// index from the point on.
macro_rules! reached_checkpoints {
    () => {
        "checkpoints.session_id = @sessionId
   AND (@helperCalls IS NOT NULL OR (
       (checkpoints.run_id, checkpoints.epoch, checkpoints.position) >= (@runId, @epoch, @position)
   AND (checkpoints.run_id = @runId
        OR checkpoints.run_id IN (SELECT value FROM json_each(@laterRunIds)))
   AND (@onlyTurn IS NULL OR (checkpoints.run_id = @runId AND checkpoints.epoch = @epoch
        AND checkpoints.turn_number = @onlyTurn))))"
    };
}

// Filter before choosing a path's earliest version, so an unavailable copy can never hide
// the first usable version of the same path taken after the move.
macro_rules! available_checkpoints {
    () => {
        concat!(
            reached_checkpoints!(),
            " AND NOT EXISTS (SELECT 1 FROM checkpoint_versions AS moving
              WHERE moving.checkpoint_id = checkpoints.checkpoint_id
                AND moving.move_origin IS NOT NULL)
              AND NOT EXISTS (SELECT 1 FROM checkpoint_uncaptured_turns AS missing
              WHERE missing.run_id = checkpoints.run_id
                AND missing.turn_number = checkpoints.turn_number AND missing.left_in IS NOT NULL)"
        )
    };
}

// The order `reached_checkpoints!` reads its checkpoints in, the order they ran, a tie kept in the
// order written.
macro_rules! reached_order {
    () => {
        "checkpoints.run_id, checkpoints.epoch, checkpoints.position, checkpoints.rowid"
    };
}

// A helper's tools share a checkpoint with the lead. A call id alone, even
// one unique within a thread, says nothing about who wrote a file.
macro_rules! selected_commands {
    () => {
        " (@helperCalls IS NULL OR (commands.executing_run_id = @runId
                AND commands.tool_call_id IN (SELECT value FROM json_each(@helperCalls))))"
    };
}

macro_rules! helper_versions {
    () => {
        concat!(
            " (@helperCalls IS NULL OR (versions.executing_run_id = @runId
                    AND versions.tool_call_id IN (SELECT value FROM json_each(@helperCalls)))
                 OR EXISTS (SELECT 1 FROM checkpoint_commands AS commands
                   WHERE commands.window_id = versions.window_id
                     AND commands.checkpoint_id = versions.checkpoint_id AND ",
            selected_commands!(),
            "))"
        )
    };
}

macro_rules! selected_versions {
    () => {
        concat!(available_checkpoints!(), " AND ", helper_versions!())
    };
}
