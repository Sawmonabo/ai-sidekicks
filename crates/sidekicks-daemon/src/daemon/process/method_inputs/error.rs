//! Why the daemon's start could not build the method tables' services.

use std::path::PathBuf;

use sidekicks_contracts::machine::id::MachineId;
use sidekicks_contracts::wire::text::TextError;
use sidekicks_ipc::registry::RegistrationError;
use sidekicks_mcp::client::McpClientError;
use sidekicks_session::addresses::ForeignPlaceError;
use sidekicks_session::readings::OpenSessionsReadError;
use sidekicks_std::port_registration::PortRegistrationError;

use crate::daemon::process::session_services::SessionServiceStartError;
use crate::daemon::process::shell_table::ShellTableStartError;

/// Why the method tables' services could not be built.
#[derive(Debug, thiserror::Error)]
pub(crate) enum MethodInputsError {
    /// Preview could not establish its private download folder.
    #[error("the Preview download folder could not be prepared")]
    Preview(#[source] sidekicks_workflow::engine::ports::PortError),
    /// The list of ports authorized for forwarding could not be read.
    #[error(transparent)]
    SharedPorts(#[from] crate::remote::shared_ports::store::SharedPortsReadError),
    /// The last voice selection could not be settled.
    #[error("the previous voice session could not be ended")]
    Voice(#[source] sidekicks_ipc::registry::HandlerError),
    /// The skill registry could not open its records or recover an interrupted save.
    #[error("the skill library could not open")]
    Skills(#[source] sidekicks_ipc::registry::HandlerError),
    /// The saved agents' file or database records could not be read.
    #[error("the saved agents could not be read")]
    Definitions(#[source] sidekicks_ipc::registry::HandlerError),
    /// The workflow engine could not start or register its wait handlers.
    #[error("the workflow engine could not start")]
    WorkflowEngine(#[source] sidekicks_workflow::engine::ports::PortError),
    /// The local record of this machine's hosted sign-in could not be read.
    #[error(transparent)]
    HostedAccount(#[from] sidekicks_store::machine::hosted_account::HostedAccountError),
    /// A driver port was registered already.
    #[error(transparent)]
    PortRegistration(#[from] PortRegistrationError),
    /// The session services could not be built.
    #[error(transparent)]
    SessionServices(#[from] SessionServiceStartError),
    /// The sessions open at the start could not be read, so the readings hold none.
    #[error(transparent)]
    OpenSessions(#[from] OpenSessionsReadError),
    /// The terminals' table could not be built.
    #[error(transparent)]
    ShellTable(#[from] ShellTableStartError),
    /// The tool servers' client could not be built.
    #[error(transparent)]
    McpClient(#[from] McpClientError),
    /// The filtered HTTP pools the MCP server sign-ins' OAuth calls go through could not be built.
    #[error("the MCP server sign-ins' HTTP pools could not be built")]
    McpSignInPools(#[source] reqwest::Error),
    /// A session place cannot be addressed on this computer.
    #[error(transparent)]
    SessionInboxAddresses(#[from] ForeignPlaceError),
    /// A method was registered twice.
    #[error(transparent)]
    Registration(#[from] RegistrationError),
    /// This machine's stored id is no device id, so neither the served socket nor a run's hold
    /// can name it.
    #[error("this computer's id {} is not a device id", machine_id.as_str())]
    MachineDeviceId {
        /// The stored id.
        machine_id: MachineId,
    },
    /// The socket's path is too long for the status read to report.
    #[error("the socket path {} cannot be reported", path.display())]
    SocketPathText {
        /// The socket's path.
        path: PathBuf,
    },
    /// A folder's path cannot be reported on the wire.
    #[error("the folder path {} cannot be reported", path.display())]
    FolderPathText {
        /// The folder's path.
        path: PathBuf,
        /// Why its text was refused.
        #[source]
        source: TextError,
    },
}
