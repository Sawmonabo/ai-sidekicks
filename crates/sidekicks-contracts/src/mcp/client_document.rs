//! The daemon's own MCP client as the relay's client metadata documents describe it, which the
//! daemon's sign-in and the control plane that serves the documents share: the name the client
//! registers under, its loopback callback, a server's own callback id, and each document's path.

/// The name the daemon's own client registers under, which a tool server shows on its consent
/// page.
pub const CLIENT_NAME: &str = "Sidekicks";

/// The path of the daemon's shared loopback callback; a server's own callback adds `/<id>`.
pub const SHARED_CALLBACK_PATH: &str = "/callback";

/// How many lowercase hex digits a server's own callback id holds.
pub const CALLBACK_ID_LENGTH: usize = 16;

/// Whether `segment` is a server's own callback id: exactly 16 lowercase hex digits.
pub fn is_callback_id(segment: &str) -> bool {
    segment.len() == CALLBACK_ID_LENGTH
        && segment
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The path, under the relay's address, of the document that lists the callback `callback_id`
/// names: `/oauth/mcp/<id>/client.json`, or `/oauth/mcp/client.json` for the shared callback.
pub fn client_document_path(callback_id: Option<&str>) -> String {
    match callback_id {
        Some(callback_id) => format!("/oauth/mcp/{callback_id}/client.json"),
        None => "/oauth/mcp/client.json".to_owned(),
    }
}
