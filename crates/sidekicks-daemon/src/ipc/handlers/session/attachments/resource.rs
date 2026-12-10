//! A working tool server's resource read for staging, in the same order the list reads one: the
//! server's working reading first, then the source the session's driver answers, then the daemon's
//! own read over the reach where the driver hands one. A resource's address names it on its server
//! and is never read as a path.

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::mcp::server::McpServerName;
use sidekicks_contracts::session::draft::SessionAttachmentRefusalCause;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_mcp::client::resources::McpResourceReadError;
use sidekicks_provider::driver::contract::ProviderDriver;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::mcp_server::resources::{
    McpResourceContent, McpResourceReadSource,
};

use crate::ipc::handlers::session::attachments::copy_failed;
use crate::ipc::handlers::session::mcp_servers::{McpServerMethods, is_server_working};

// The cause a server the session does not read as working, or its provider does not run, is
// refused with, nothing asked of it.
const SERVER_NOT_RUNNING: &str = "Server not running";

// The cause a server whose sign-in the provider holds is refused with; its sign-in is never read.
const SIGNED_IN_BY_PROVIDER: &str = "Signed in by the provider";

// The cause a read that answered no content is refused with, so no item goes unanswered.
const NO_CONTENT: &str = "No content";

// The causes a failed read is refused with, each naming only the failure's kind; the failure
// itself goes to the service log, since it can carry the server's address, headers or command.
const READ_FAILED: &str = "Read failed";
const PROVIDER_REFUSED: &str = "Refused by the provider";
const NO_ANSWER: &str = "No answer";
const TURN_RUNNING: &str = "Turn running";
const SERVER_UNREACHABLE: &str = "Server unreachable";
const UNREADABLE_CONTENT: &str = "Unreadable content";

/// The contents `server_name` answers for `uri` in `session_id`, in the server's order, or the
/// item's refusal: a server not working, one whose sign-in the provider holds, a read that failed,
/// or one that answered nothing. No connection is opened and the driver is
/// not asked for a server that is not working.
pub(crate) async fn read_resource(
    servers: &McpServerMethods,
    driver: &dyn ProviderDriver,
    session_id: SessionId,
    server_name: &McpServerName,
    uri: &NonEmptyText,
) -> Result<Vec<McpResourceContent>, SessionAttachmentRefusalCause> {
    if !is_server_working(&servers.statuses, session_id, server_name) {
        return Err(copy_failed(SERVER_NOT_RUNNING));
    }
    let source = driver
        .read_mcp_resource(session_id, server_name.clone(), uri.as_str().to_owned())
        .await
        .map_err(|error| read_failed(&error, driver_failure_cause(&error), server_name))?;
    let contents = match source {
        McpResourceReadSource::Read(contents) => contents,
        McpResourceReadSource::Reach { binding, reach } => servers
            .client
            .read_server_resource(session_id, &binding, *reach, uri.as_str(), &servers.spawner)
            .await
            .map_err(|error| read_failed(&error, client_failure_cause(&error), server_name))?,
        McpResourceReadSource::SignedInByProvider => {
            return Err(copy_failed(SIGNED_IN_BY_PROVIDER));
        }
    };
    if contents.is_empty() {
        return Err(copy_failed(NO_CONTENT));
    }
    Ok(contents)
}

/// The name a resource's content is stored and shown under: the last non-empty segment of its
/// address, else the server's name.
pub(super) fn resource_name(uri: &str, server_name: &McpServerName) -> String {
    uri.rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or_else(|| server_name.as_str())
        .to_owned()
}

/// A content's file name and its bytes: a text's UTF-8 bytes, a blob's decoded ones. The media
/// type the server declared is left out, since the store reads the type from the bytes.
pub(super) fn content_file(
    content: McpResourceContent,
    server_name: &McpServerName,
) -> (String, Vec<u8>) {
    match content {
        McpResourceContent::Text { uri, text, .. } => {
            (resource_name(&uri, server_name), text.into_bytes())
        }
        McpResourceContent::Blob { uri, bytes, .. } => (resource_name(&uri, server_name), bytes),
    }
}

// A read that failed, logged whole and refused with `cause`, its kind in plain words.
fn read_failed(
    error: &(dyn std::error::Error + 'static),
    cause: &'static str,
    server_name: &McpServerName,
) -> SessionAttachmentRefusalCause {
    tracing::warn!(
        error = error,
        server_name = server_name.as_str(),
        "a session's tool server's resource could not be read for staging"
    );
    copy_failed(cause)
}

// The cause of the driver's failed read: a server its provider does not run reads as the working
// check's, and every other failure by its kind alone.
fn driver_failure_cause(error: &DriverError) -> &'static str {
    match error {
        DriverError::Refused(refusal) if refusal.code == RefusalCode::McpServerNotRunning => {
            SERVER_NOT_RUNNING
        }
        DriverError::Refused(_) => PROVIDER_REFUSED,
        DriverError::Unanswered(_) => NO_ANSWER,
        DriverError::SessionTurnInFlight { .. } => TURN_RUNNING,
        DriverError::SteerTurnEnded(_)
        | DriverError::RunRefused(_)
        | DriverError::CapabilityProbe(_)
        | DriverError::ExecutableUnresolvable(_)
        | DriverError::ModelCatalogUnreadable(_)
        | DriverError::ProviderAxisInvalid(_)
        | DriverError::RuleNotKept(_)
        | DriverError::SkillNotListed(_)
        | DriverError::NoPersonServerEntry(_)
        | DriverError::SignInFailed(_)
        | DriverError::Internal(_) => READ_FAILED,
    }
}

// The cause of the daemon's own failed read, by its kind.
fn client_failure_cause(error: &McpResourceReadError) -> &'static str {
    match error {
        McpResourceReadError::Reach(_) => SERVER_UNREACHABLE,
        McpResourceReadError::Read(_) => READ_FAILED,
        McpResourceReadError::Unreadable => UNREADABLE_CONTENT,
    }
}
