//! Native controls for one Claude Code sign-in process. Callback inputs are borrowed only for
//! writing. Waiting for a reply needs just the operation.

use std::io;

use serde::{Deserialize, Serialize};
use sidekicks_provider::inbound_json::decode_inbound_json;
use sidekicks_provider::lenient_object;
use strum::EnumDiscriminants;

use super::compose_control_request;
use super::inbound::{ClaudeControlOutcome, ClaudeControlResponse, read_object};
use crate::session::frame_observation::ClaudeStreamFrameRead;

/// A sign-in request for the process that owns the browser exchange.
#[derive(Serialize, EnumDiscriminants)]
#[serde(tag = "subtype")]
#[strum_discriminants(
    name(SignInOperation),
    doc = "The operation whose reply is expected, without any private input."
)]
pub(crate) enum SignInRequest<'a> {
    /// Request browser addresses from Claude Code.
    #[serde(rename = "claude_authenticate")]
    Authenticate {
        /// Select a Claude.ai subscription login.
        #[serde(rename = "loginWithClaudeAi")]
        login_with_claude_ai: bool,
    },
    /// Wait for the browser to return directly to Claude Code.
    #[serde(rename = "claude_oauth_wait_for_completion")]
    Wait,
    /// Return the manual response to the same process.
    #[serde(rename = "claude_oauth_callback")]
    Callback {
        /// The authorization code supplied by the person.
        #[serde(rename = "authorizationCode")]
        code: &'a str,
        /// The accompanying state supplied by the person.
        state: &'a str,
    },
}

/// The outcome of the requested operation. Addresses still need the driver's host check.
pub(crate) enum SignInReply {
    /// The addresses supplied by Claude Code.
    Addresses {
        /// Browser return to the local listener, when available.
        automatic_url: Option<String>,
        /// Browser return by pasting a code.
        manual_url: String,
    },
    /// Claude Code acknowledged completion of the wait or callback.
    Completed,
    /// Only the initial request can supply a reason, still subject to sign-in redaction.
    Refused(Option<String>),
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Addresses {
    automatic_url: Option<String>,
    manual_url: String,
}

lenient_object!(Addresses);

impl SignInRequest<'_> {
    /// Encodes exactly one newline-terminated control frame for the child's input.
    pub(crate) fn encode(&self) -> Vec<u8> {
        compose_control_request(SignInOperation::from(self).request_id(), self)
    }
}

impl SignInOperation {
    /// Ignores unrelated events and replies. Malformed input fails without quoting the frame.
    pub(crate) fn read_reply(self, line: &[u8]) -> io::Result<Option<SignInReply>> {
        if line.iter().all(u8::is_ascii_whitespace) {
            return Ok(None);
        }
        let text = decode_inbound_json(line);
        let frame = ClaudeStreamFrameRead::read(&text).ok_or_else(invalid_reply)?;
        if frame.frame_type() != "control_response" {
            return Ok(None);
        }
        let answer = ClaudeControlResponse::read(&text).ok_or_else(invalid_reply)?;
        if answer.request_id != self.request_id() {
            return Ok(None);
        }
        let reply = match answer.outcome {
            ClaudeControlOutcome::Malformed => return Err(invalid_reply()),
            ClaudeControlOutcome::Refused { error, .. } => {
                // Never forward anything that could echo the person's callback input.
                SignInReply::Refused(matches!(self, Self::Authenticate).then_some(error))
            }
            ClaudeControlOutcome::Success(answer) => match self {
                Self::Authenticate => {
                    let addresses = answer
                        .response
                        .and_then(|body| read_object::<Addresses>(body.get()))
                        .filter(|addresses| !addresses.manual_url.trim().is_empty())
                        .ok_or_else(invalid_reply)?;
                    SignInReply::Addresses {
                        automatic_url: addresses.automatic_url.filter(|url| !url.trim().is_empty()),
                        manual_url: addresses.manual_url,
                    }
                }
                Self::Wait | Self::Callback => SignInReply::Completed,
            },
        };
        Ok(Some(reply))
    }

    // Each operation runs at most once per process, so its request id is stable.
    fn request_id(self) -> &'static str {
        match self {
            Self::Authenticate => "sign-in-authenticate",
            Self::Wait => "sign-in-wait",
            Self::Callback => "sign-in-callback",
        }
    }
}

fn invalid_reply() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "invalid Claude Code sign-in reply",
    )
}
