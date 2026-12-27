//! The receipted sign-in and sign-out commands: a press is answered once per key, its target read
//! from the binding and acted on inside the receipt. A sign-in's page address is served and never
//! saved, so a retry under the key answers the acknowledgment alone and starts nothing; a
//! sign-out answers `{}`, and a retry under the key replays it. A press keeps the address its
//! target read as for the binding, and once answered settles the owed sign-outs.

use std::sync::Arc;

use sidekicks_contracts::mcp::governance::McpServerSignInUnsupportedReason;
use sidekicks_contracts::mcp::server::requests::{
    McpServerSignInRequest, McpServerSignInResponse, McpServerSignOutRequest,
};
use sidekicks_contracts::method_descriptor::EmptyPayload;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::HandlerError;

use crate::errors::McpRefusal;
use crate::mutation::service::command::{McpCommand, McpCommandAnswer};
use crate::mutation::service::{McpMutationService, response_of, response_value};
use crate::sign_in::server::SignInTargetReads;
use crate::sign_in::service::{SignInService, SignInTarget, addressed_server};
use crate::sign_in::sign_out::owed::OwedSignOuts;

/// The receipted sign-in and sign-out commands the daemon's handlers forward to.
pub struct McpSignInCommands {
    mutations: Arc<McpMutationService>,
    sign_ins: Arc<SignInService>,
    targets: Arc<SignInTargetReads>,
    owed: Arc<OwedSignOuts>,
}

/// A command's request, keyed by the press in whichever scope it names its binding.
trait CommandRequest {
    /// The press's key; a retry reuses it.
    fn idempotency_key(&self) -> &ClientUuid;
}

impl McpSignInCommands {
    /// The commands over the receipts of `mutations`, the launches of `sign_ins`, the target
    /// reads `targets` and the owed sign-outs `owed`, which each press keeps its address in and
    /// settles once answered.
    pub fn new(
        mutations: Arc<McpMutationService>,
        sign_ins: Arc<SignInService>,
        targets: SignInTargetReads,
        owed: Arc<OwedSignOuts>,
    ) -> Self {
        let targets = Arc::new(targets);
        targets
            .inventory
            .observe_sign_ins(&targets, &sign_ins.custody);
        Self {
            mutations,
            sign_ins,
            targets,
            owed,
        }
    }

    /// Starts a sign-in to `request`'s binding once per key, answering the sign-in page's address,
    /// and a retry under the key with the acknowledgment alone. Refuses as the receipt, the target
    /// read and the launch refuse.
    pub async fn sign_in(
        &self,
        request: McpServerSignInRequest,
    ) -> Result<McpServerSignInResponse, HandlerError> {
        let binding = request.binding();
        let answer = self
            .mutations
            .run_command(
                McpCommand::SignIn,
                request.idempotency_key(),
                &request,
                &binding,
                || async {
                    let read = self
                        .targets
                        .read(&binding, request.idempotency_key().clone())
                        .await?;
                    let authorization_url = if read.target.source.native {
                        self.sign_ins
                            .launch_native(&read.target, &read.provider_accounts)
                            .await?
                    } else {
                        self.note_declared(&read.target).await;
                        self.sign_ins
                            .launch(&read.target, &read.scopes, &read.provider_accounts)
                            .await?
                    };
                    Ok(McpCommandAnswer {
                        served: response_value(&McpServerSignInResponse {
                            authorization_url: Some(authorization_url),
                        }),
                        saved: response_value(&McpServerSignInResponse {
                            authorization_url: None,
                        }),
                    })
                },
            )
            .await;
        self.owed.start_settle();
        response_of(answer?).map_err(HandlerError::Refused)
    }

    /// Signs out of the server `request`'s binding reaches once per key, answering `{}`, and a
    /// retry under the key with the same answer: the server its address reads as, or where it no
    /// longer reads, the one it last read as. Refuses as the receipt and the address read refuse,
    /// `mcp.server.signInUnsupported` for a binding no sign-in reaches or whose address never
    /// read, `mcp.bindingStoreUnavailable` when the address key or the binding store cannot be
    /// used, and `mcp.server.signOutFailed` when the keychain keeps the sign-in.
    pub async fn sign_out(
        &self,
        request: McpServerSignOutRequest,
    ) -> Result<EmptyPayload, HandlerError> {
        let binding = request.binding();
        let answer = self
            .mutations
            .run_command(
                McpCommand::SignOut,
                request.idempotency_key(),
                &request,
                &binding,
                || async {
                    let driver = self.sign_ins.providers.lookup(binding.provider())?;
                    let (declaration, candidates, mut accounts) =
                        self.targets.find_declaration(&binding).await?;
                    if declaration.native_signed_in.is_some() {
                        let account = accounts.remove(binding.provider());
                        let unsupported = || {
                            HandlerError::Refused(
                                McpRefusal::ServerSignInUnsupported {
                                    binding: Box::new(binding.clone()),
                                    reason: McpServerSignInUnsupportedReason::NoProviderFlow,
                                }
                                .into(),
                            )
                        };
                        let account = account.ok_or_else(unsupported)?;
                        let native = Arc::clone(&driver)
                            .native_mcp_sign_in(&binding)
                            .ok_or_else(unsupported)?;
                        self.sign_ins.end_native_flow(&binding, &account).await;
                        native.sign_out_native(account, binding.clone()).await?;
                        driver.reread_live_mcp_statuses().await;
                    } else {
                        let address = self
                            .targets
                            .read_sign_out_address(&declaration, &candidates, &accounts)
                            .await?;
                        let digest = self
                            .owed
                            .sign_out_digest(&binding, address.as_ref())
                            .await
                            .map_err(|error| HandlerError::Refused(McpRefusal::from(error).into()))?
                            .ok_or_else(|| {
                                HandlerError::Refused(
                                    McpRefusal::ServerSignInUnsupported {
                                        binding: Box::new(binding.clone()),
                                        reason: McpServerSignInUnsupportedReason::AddressUnreadable,
                                    }
                                    .into(),
                                )
                            })?;
                        self.sign_ins
                            .sign_out(&binding, &digest)
                            .await
                            .map_err(|refusal| HandlerError::Refused(refusal.into()))?;
                    }
                    let signed_out = response_value(&EmptyPayload {});
                    Ok(McpCommandAnswer {
                        served: signed_out.clone(),
                        saved: signed_out,
                    })
                },
            )
            .await;
        self.owed.start_settle();
        response_of(answer?).map_err(HandlerError::Refused)
    }

    // Keeps the address `target` reached as its binding's last declared one, so a press after the
    // address changed owes the old one's sign-out; a write that fails is logged and the press goes
    // on, since the next read keeps it.
    async fn note_declared(&self, target: &SignInTarget) {
        let Some(server) = addressed_server(target) else {
            return;
        };
        if let Err(error) = self
            .owed
            .note_declared(&target.source.binding, &server.address)
            .await
        {
            tracing::warn!(
                error = &error as &(dyn std::error::Error + 'static),
                "an MCP binding's last declared address was not kept"
            );
        }
    }
}

// Reads each request's key from every scope arm its binding may be named in.
macro_rules! command_request {
    ($($request:ident),+) => {$(
        impl CommandRequest for $request {
            fn idempotency_key(&self) -> &ClientUuid {
                match self {
                    $request::User { client_idempotency_key, .. }
                    | $request::Project { client_idempotency_key, .. }
                    | $request::Local { client_idempotency_key, .. }
                    | $request::Plugin { client_idempotency_key, .. }
                    | $request::Connector { client_idempotency_key, .. }
                    | $request::Managed { client_idempotency_key, .. } => client_idempotency_key,
                }
            }
        }
    )+};
}

command_request!(McpServerSignInRequest, McpServerSignOutRequest);

/// One sign-in may serve both providers. A single watcher coalesces custody updates and ends
/// with the service, including renewals that lose a credential without a sign-out request.
pub(super) fn follow_sign_ins(
    custody: &super::credential_store::SignInCustody,
    providers: Arc<sidekicks_provider::driver::registry::ProviderRegistry>,
    stop: tokio_util::sync::CancellationToken,
) {
    let mut changes = custody.signed_in_servers();
    tokio::spawn(async move {
        tokio::select! {
            () = stop.cancelled() => {},
            () = async {
                while changes.changed().await.is_ok() {
                    for (_, driver) in providers.drivers() {
                        driver.reread_live_mcp_statuses().await;
                    }
                }
            } => {}
        }
    });
}
