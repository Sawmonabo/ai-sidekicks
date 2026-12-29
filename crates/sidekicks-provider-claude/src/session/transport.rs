//! The seam between a Claude session and the process that runs it: the control requests the daemon
//! sends and their answers, the requests the process sends and the daemon's answers, the user
//! messages it reads, what the process declares about itself, the reads of a short control-only
//! process, and the channel that carries them.

use std::time::Duration;

use serde::Serialize;

pub(crate) mod channel;
pub(crate) mod control;
pub(crate) mod declarations;
pub(crate) mod inbound;
pub(crate) mod mcp_status;
pub(crate) mod readings;
pub(crate) mod sign_in;
pub(crate) mod spawn_legs;
pub(crate) mod user_message;

/// How long a request to the Claude Code process, a control request or an input write, waits for
/// its answer before it is withdrawn.
pub(crate) const CLAUDE_REQUEST_DEADLINE: Duration = Duration::from_secs(60);

#[derive(Serialize)]
struct ControlRequestLine<'line, Request> {
    #[serde(rename = "type")]
    frame_type: &'static str,
    request_id: &'line str,
    request: &'line Request,
}

/// Frames a control request for a session or a dedicated sign-in process.
pub(super) fn compose_control_request(request_id: &str, request: &impl Serialize) -> Vec<u8> {
    compose_line(&ControlRequestLine {
        frame_type: "control_request",
        request_id,
        request,
    })
}

/// One input line with its terminating newline.
pub(super) fn compose_line(frame: &impl Serialize) -> Vec<u8> {
    let mut line = serde_json::to_vec(frame)
        .expect("an input frame holds only strings, numbers and JSON, which always serialize");
    line.push(b'\n');
    line
}
