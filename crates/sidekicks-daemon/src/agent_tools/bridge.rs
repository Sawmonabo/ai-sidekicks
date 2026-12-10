//! The agent verbs' part of the daemon: the handles an `agent_run` answers, kept in the daemon's
//! own table so they outlive the tool server and the daemon.

#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "the agent verbs' handler mints, resolves, lists and closes the handles"
    )
)]
pub(crate) mod handles;
pub(crate) mod schema;
