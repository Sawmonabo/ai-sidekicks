//! Refusal codes (`data.type`), fallback categories (`data.category`) and HTTP statuses.
//! TypeScript gets a union of codes and a record of their categories.

use serde::{Deserialize, Serialize};

use self::declaration::refusal_codes;
use crate::jsonrpc::error_code::JsonRpcErrorCode;
use crate::jsonrpc::refusal::category::{KnownRefusalCategory, RefusalCategory};

pub mod category;
mod declaration;

refusal_codes! {
    /// `account.signIn` on a machine already signed in to the hosted account; nothing starts.
    AccountAlreadySignedIn = "account.alreadySignedIn" (FailedPrecondition, 409);
    /// A signed-in machine tried to open a chain that already holds statements.
    AccountChainAlreadyOpen = "account.chain.alreadyOpen" (FailedPrecondition, 409);
    /// The machine has no verified sign-in for the requested hosted account operation.
    AccountNotSignedIn = "account.notSignedIn" (FailedPrecondition, 409);
    /// The `WebAuthn` ceremony challenge presented at verification is unknown, already consumed, or
    /// expired.
    AccountPasskeyChallengeInvalid = "account.passkey.challengeInvalid" (InvalidArgument, 400);
    /// A `WebAuthn` registration or assertion response failed verification.
    AccountPasskeyVerificationFailed = "account.passkey.verificationFailed" (InvalidArgument, 400);
    /// The `relayAddress` given to `account.signIn` is not a relay address; nothing is set and no
    /// sign-in starts.
    AccountRelayAddressInvalid = "account.relay.addressInvalid" (InvalidArgument, 422);
    /// `account.signIn` on a machine with no relay address set and none given in the request.
    AccountRelayNotConfigured = "account.relay.notConfigured" (FailedPrecondition, 409);
    /// The sign-in page's approval or account creation named a pushed authorization request that
    /// is unknown, expired or already spent; nothing is approved or created.
    AccountSignInRequestExpired = "account.signIn.requestExpired" (InvalidArgument, 400);
    /// A control on one named child of a run was refused: the child has ended or its provider
    /// declined.
    AgentChildRunControlRefused = "agent.childRun.controlRefused" (FailedPrecondition, 409);
    /// A child control or queue verb named a child handle that names no child of the run.
    AgentChildRunNotFound = "agent.childRun.notFound" (NotFound, 404);
    /// `agent.command.background` named a command that is not waiting in the foreground.
    AgentCommandNotInForeground = "agent.command.notInForeground" (FailedPrecondition, 409);
    /// `agent.command.stop` reached the provider, which answered that the command still runs.
    AgentCommandNotStopped = "agent.command.notStopped" (FailedPrecondition, 409);
    /// `agent.command.write` named a command that takes no input and has no prompt open.
    AgentCommandTakesNoInput = "agent.command.takesNoInput" (FailedPrecondition, 409);
    /// `agent.definition.export` could not write a definition's file into the chosen folder.
    AgentDefinitionExportWriteFailed = "agent.definition.exportWriteFailed" (Internal, 500);
    /// Requested definition name already exists, compared case-insensitively under full Unicode
    /// case folding.
    AgentDefinitionNameConflict = "agent.definition.nameConflict" (AlreadyExists, 409);
    /// No definition with the given `definitionId` exists on this machine.
    AgentDefinitionNotFound = "agent.definition.notFound" (NotFound, 404);
    /// The definition exists but cannot currently produce a runnable agent.
    AgentDefinitionResolutionRefused = "agent.definition.resolutionRefused"
        (FailedPrecondition, 409);
    /// The definition registry could not be read: the library's own list read renders this refusal
    /// in place of its rows rather than an empty library, and a run that names a saved agent
    /// refuses rather than starting one the registry could not describe.
    AgentDefinitionUnreadable = "agent.definition.unreadable" (Unavailable, 503);
    /// The registry refused an edit or deletion of a saved agent.
    AgentDefinitionUpdateRefused = "agent.definition.updateRefused" (FailedPrecondition, 409);
    /// A `clientIdempotencyKey` was reused with a differing payload.
    AgentInterventionIdempotencyConflict = "agent.intervention.idempotencyConflict"
        (InvalidArgument, 422);
    /// Agent does not exist in the session (`data.fields`: `agentId`).
    AgentNotFound = "agent.notFound" (NotFound, 404);
    /// An unregistered driver, an option the driver cannot apply, or a switch that cannot carry
    /// the current model to another provider or names an unavailable window or speed. A provider
    /// may refuse the model it was asked to start. The provider decides the effort it applies.
    AgentProviderAxisInvalid = "agent.providerAxisInvalid" (InvalidArgument, 422);
    /// A change to a waiting message refused: a removal (`agent.queueItem.cancel`) or an edit
    /// (`agent.queueItem.create` with `replacesQueueItemId`) of a message the agent has already
    /// taken, a removal or an edit of one the provider did not give back, its withdraw failing or
    /// passing the daemon's ten-second withdraw deadline, which then reads not delivered, a removal
    /// of a helper's message that reads not delivered (a lead item that reads not delivered is
    /// removed), or an `agent.queueItem.reorder` whose list is not exactly the waiting items.
    AgentQueueItemChangeRefused = "agent.queueItem.changeRefused" (FailedPrecondition, 409);
    /// A change (`agent.queueItem.cancel`, an edit through `agent.queueItem.create` with
    /// `replacesQueueItemId`, or `agent.queueItem.reorder`) named a queue item the queue does not
    /// hold: an id it never stored, an item of another session, or one of another queue than the
    /// call names.
    AgentQueueItemNotFound = "agent.queueItem.notFound" (NotFound, 404);
    /// New queued run-control work was rejected fail-closed because the daemon's queue-persistence
    /// layer is unavailable.
    AgentQueueItemPersistenceUnavailable = "agent.queueItem.persistenceUnavailable"
        (Unavailable, 503);
    /// A send (`agent.queueItem.create`) whose session's lead run started, ended or was continued
    /// between each read of it and the write that sends into it, every time the daemon tried.
    AgentQueueItemRunChanged = "agent.queueItem.runChanged" (Aborted, 409);
    /// Requested state transition is not allowed from the current run state.
    AgentRunInvalidTransition = "agent.run.invalidTransition" (FailedPrecondition, 409);
    /// A read of a child run's rows named a run that has no parent.
    AgentRunNotChild = "agent.run.notChild" (FailedPrecondition, 409);
    /// Run does not exist.
    AgentRunNotFound = "agent.run.notFound" (NotFound, 404);
    /// Run recovery failed due to an internal error.
    AgentRunRecoveryFailed = "agent.run.recoveryFailed" (Internal, 500);
    /// An `agent.run.pause` or `agent.run.resume` whose `expectedRunVersion` is not the run's
    /// current version, older or newer.
    AgentRunVersionStale = "agent.run.versionStale" (Aborted, 409);
    /// Approval request has already been resolved.
    ApprovalAlreadyResolved = "approval.alreadyResolved" (FailedPrecondition, 409);
    /// `approval.denial.override` names a `denialId` the daemon holds no block for.
    ApprovalDenialNotFound = "approval.denial.notFound" (NotFound, 404);
    /// `approval.denial.override` names a block the provider's own reviewer marked not overridable
    /// (`overridable: false`), so no person can overrule it.
    ApprovalDenialNotOverridable = "approval.denial.notOverridable" (FailedPrecondition, 409);
    /// Approval request does not exist.
    ApprovalNotFound = "approval.notFound" (NotFound, 404);
    /// A permission check or approval mutation was rejected fail-closed because the daemon's
    /// approval-persistence layer is unavailable.
    ApprovalPersistenceUnavailable = "approval.persistenceUnavailable" (Unavailable, 503);
    /// Approval request was canceled and can no longer be resolved.
    ApprovalRequestCanceled = "approval.requestCanceled" (FailedPrecondition, 409);
    /// `approval.resolve` sent an answer its request cannot take, and nothing was recorded.
    ApprovalResolutionInvalid = "approval.resolutionInvalid" (InvalidArgument, 422);
    /// Approval rule has already been revoked.
    ApprovalRuleAlreadyRevoked = "approval.rule.alreadyRevoked" (FailedPrecondition, 409);
    /// Approval rule does not exist where the provider keeps it.
    ApprovalRuleNotFound = "approval.rule.notFound" (NotFound, 404);
    /// `approval.resolve` recorded the answer and the provider took it, but the provider could not
    /// keep the rule the answer asked for, so the resolution records no remembered scope; or
    /// `approval.rule.revoke` or `mcp.server.delete` could not take a rule out of a project's rule
    /// file (one the daemon does not edit, or one it could not write), so the rule still applies.
    ApprovalRuleNotKept = "approval.rule.notKept" (Internal, 500);
    /// A client's `artifact.publish` declared `artifactType: "file"`.
    ArtifactFilePublishRefused = "artifact.filePublishRefused" (InvalidArgument, 422);
    /// An `artifact.publish` or `artifact.ingest.start` reused a `clientIdempotencyKey` with a
    /// differing request; what the key first answered is untouched (`data.fields`: `artifactId`
    /// of a publish's first manifest, or `ingestId` of an opening's first stream).
    ArtifactIdempotencyConflict = "artifact.idempotencyConflict" (InvalidArgument, 422);
    /// `artifact.ingest.start`, or a client's `artifact.publish` once its frame is read, refused
    /// because the open-upload count (ingest streams and client publishes in flight together) has
    /// reached `max_active_ingest_streams` or the spool's volume, read at admission, has no room
    /// for this declaration beside the open uploads' reservations.
    ArtifactIngestCapacityExhausted = "artifact.ingest.capacityExhausted" (ResourceExhausted, 429);
    /// An ingest stream call that cannot proceed and cannot be retried in place, with
    /// `data.fields.reason` naming why: `sequenceBroken` (a sequence gap, regression, or same-
    /// sequence different-bytes chunk, which terminates the live stream and deletes its spool),
    /// `lifetimeExpired` (a call on a stream past `max_ingest_stream_lifetime`), `unknownStream`
    /// (an `ingestId` the daemon does not hold, a terminated stream's among them),
    /// `alreadyCompleted` (an `artifact.ingest.write` on a completed stream) or
    /// `completionRecordMismatch` (a retried `artifact.ingest.complete` whose saved result no
    /// longer carries the digest it was committed under, which ends the stream rather than answer
    /// it).
    ArtifactIngestStreamInvalid = "artifact.ingest.streamInvalid" (Aborted, 409);
    /// Artifact does not exist.
    ArtifactNotFound = "artifact.notFound" (NotFound, 404);
    /// `data.fields.reason` names which bound it hit.
    ArtifactTooLarge = "artifact.tooLarge" (ResourceExhausted, 413);
    /// A test, sign-in or signing secret rotation lacks a required delivery setting.
    AttentionDeliveryNotConfigured = "attention.delivery.notConfigured" (FailedPrecondition, 409);
    /// The service could not start the Microsoft sign-in.
    AttentionDeliverySignInFailed = "attention.delivery.signInFailed" (Unavailable, 503);
    /// The mail server takes a password.
    AttentionDeliverySignInUnsupported = "attention.delivery.signInUnsupported" (Unimplemented, 422);
    /// The keychain holding a channel's secret is locked or unavailable.
    AttentionDeliveryStoreUnavailable = "attention.delivery.storeUnavailable" (Unavailable, 503);
    /// The web address lacks an HTTP or HTTPS scheme or a host.
    AttentionWebAddressNotAnAddress = "attention.webAddress.notAnAddress" (InvalidArgument, 422);
    /// `connection.initialize` with the right session token from a process the daemon itself
    /// started outside the person's terminals, such as a command an agent ran, from one a provider
    /// service the daemon holds a connection to started, or from one the system could not name or
    /// trace to its first process.
    AuthCallerRefused = "auth.callerRefused" (PermissionDenied);
    /// `DPoP` proof does not match the bound token.
    AuthDpopMismatch = "auth.dpopMismatch" (Unauthenticated, 401);
    /// Token does not have the required scope for this operation.
    AuthInsufficientScope = "auth.insufficientScope" (PermissionDenied, 403);
    /// Authentication token has expired.
    AuthTokenExpired = "auth.token.expired" (Unauthenticated, 401);
    /// Authentication token is malformed or invalid.
    AuthTokenInvalid = "auth.token.invalid" (Unauthenticated, 401);
    /// A channel frame failed the Noise transport's decryption (replayed, reordered, altered or
    /// forged, which no receiver can tell apart), on either carrier; the channel closes and the
    /// next connection runs a fresh handshake.
    ChannelDecryptionFailed = "channel.decryptionFailed" (Aborted);
    /// A fresh offer cannot replace a direct carrier in use. The device can restart ICE.
    ChannelDirectPathAlreadyDirect = "channel.directPath.alreadyDirect" (FailedPrecondition);
    /// The machine cannot read the device's offer.
    ChannelDirectPathOfferInvalid = "channel.directPath.offerInvalid" (InvalidArgument);
    /// The machine runs none of the channel profiles the device offered, on either carrier, so it
    /// closes the connection with this code.
    ChannelNoCommonProfile = "channel.noCommonProfile" (Unimplemented);
    /// Sending to the cloud refused because the account's stored sign-in kind lacks the provider's
    /// cloud (`data.fields`: `CloudAccountNotEntitledDetails`).
    CloudAccountNotEntitled = "cloud.accountNotEntitled" (PermissionDenied, 403);
    /// Sending to the cloud refused because the provider needs a GitHub remote and the project has
    /// none.
    CloudGithubRemoteRequired = "cloud.githubRemoteRequired" (FailedPrecondition, 409);
    /// Git could not apply any part of this attempt, or the worktree could not be imported.
    CloudTaskApplyFailed = "cloud.task.applyFailed" (FailedPrecondition, 409);
    /// A diff read for an attempt the cloud task does not have.
    CloudTaskAttemptMissing = "cloud.task.attemptMissing" (NotFound, 404);
    /// A diff read for a cloud session, which has no diff.
    CloudTaskDiffUnsupported = "cloud.task.diffUnsupported" (InvalidArgument, 422);
    /// A start naming no environment, on a provider that needs one, in a project with no stored
    /// label.
    CloudTaskEnvironmentRequired = "cloud.task.environmentRequired" (InvalidArgument, 422);
    /// A read or a bring-back naming cloud work the daemon does not hold.
    CloudTaskNotFound = "cloud.task.notFound" (NotFound, 404);
    /// A diff read for a task its provider has not reported ready: still pending, or failed, which
    /// never becomes ready.
    CloudTaskNotReady = "cloud.task.notReady" (FailedPrecondition, 409);
    /// A start on a chat or terminal session; only a project session sends to the cloud.
    CloudTaskSessionKindUnsupported = "cloud.task.sessionKindUnsupported"
        (FailedPrecondition, 409);
    /// A call past the connection's calls in flight, refused at once.
    ConnectionCallLimitReached = "connection.call.limitReached" (ResourceExhausted);
    /// Second `connection.initialize` on a connection with latched outcome.
    ConnectionHandshakeAlreadyCompleted = "connection.handshake.alreadyCompleted"
        (FailedPrecondition);
    /// Any method but `connection.initialize` called before the handshake.
    ConnectionHandshakeRequired = "connection.handshake.required" (FailedPrecondition);
    /// An inbound message passed the 7 MiB cap on its JSON or the 4 MiB cap on its attachments.
    ConnectionMessageTooLarge = "connection.message.tooLarge"
        (ResourceExhausted, 413; InvalidRequest);
    /// A subscribe call found its connection already holding 10,000 open subscriptions; it may
    /// be sent again once one closes.
    ConnectionSubscriptionLimitReached = "connection.subscription.limitReached"
        (ResourceExhausted, 429);
    /// The client cannot reach the daemon's OS-local socket or named pipe, or its link to the
    /// daemon is down.
    ConnectionUnavailable = "connection.unavailable" (Unavailable, 503);
    /// The client's version is above the daemon's highest supported version.
    ConnectionVersionCeilingExceeded = "connection.version.ceilingExceeded" (FailedPrecondition);
    /// The client's version is below the daemon's lowest supported version.
    ConnectionVersionFloorExceeded = "connection.version.floorExceeded" (FailedPrecondition);
    /// A mutating call on a connection whose handshake settled as incompatible.
    ConnectionVersionMismatch = "connection.version.mismatch" (FailedPrecondition);
    /// The chosen backup destination is unavailable or overlaps managed storage.
    DaemonBackupFolderRefused = "daemon.backup.folderRefused" (FailedPrecondition, 409);
    /// Offline restore found no matching backup and changed nothing.
    DaemonBackupNotFound = "daemon.backup.notFound" (NotFound, 404);
    /// An erase or export start while an erase holds the store.
    DaemonDataEraseRunning = "daemon.data.eraseRunning" (FailedPrecondition, 409);
    /// `daemon.data.erase` refused before its answer, so nothing was erased: the keychain the erase
    /// must empty is locked or cannot be used. `data.fields.cause` is `locked` (drawn `Unlock the
    /// keychain, then try again.`) or `unavailable` (drawn `The keychain cannot be used right now.
    /// Nothing was erased.`).
    DaemonDataStoreUnavailable = "daemon.data.storeUnavailable" (Unavailable, 503);
    /// An export or erase start while an export runs. `data.fields.jobId` names the job
    /// the caller can follow or cancel.
    DaemonDataExportAlreadyRunning = "daemon.dataExport.alreadyRunning" (FailedPrecondition, 409);
    /// `daemon.dataExport.start` named a folder that already exists; an export writes only into a
    /// new folder.
    DaemonDataExportDestinationAlreadyExists = "daemon.dataExport.destination.alreadyExists"
        (AlreadyExists, 409);
    /// `daemon.dataExport.start` named a folder that cannot be made: its parent is missing or not
    /// writable. `data.fields.path` names the folder.
    DaemonDataExportDestinationNotWritable = "daemon.dataExport.destination.notWritable"
        (PermissionDenied, 403);
    /// An export subscription or cancellation named a job outside the two latest jobs
    /// started since the service last restarted.
    DaemonDataExportNotFound = "daemon.dataExport.notFound" (NotFound, 404);
    /// The daemon program's erase or restore mode found the data folder held, by a running service
    /// among others, so it changed nothing; it answers on its standard output, not the socket.
    /// `data.fields.processId` names the holder when the process id it recorded reads.
    DaemonDataFolderHeld = "daemon.dataFolder.held" (FailedPrecondition, 409);
    /// A request would pass a daemon limit.
    DaemonLimitExceeded = "daemon.limitExceeded" (ResourceExhausted, 429);
    /// The answer to a `connection.initialize` carrying the start's session token while the service
    /// repairs its database file, when it serves only the lifecycle verbs on that connection, so
    /// `daemon.stop` or `daemon.restart` ends the repair.
    DaemonRepairing = "daemon.repairing" (Unavailable, 503);
    /// A mutating call refused by the whole service until the restart's recovery pass has listed
    /// the sessions it rebuilds, a call with no top-level `sessionId` until the pass ends, since it
    /// can reach any session through a project, a mount, a workspace or a tree, or any call while
    /// the local store is unavailable.
    DaemonWriteRefused = "daemon.writeRefused" (Unavailable, 503);
    /// The time to confirm or claim the device link has passed.
    DeviceLinkExpired = "device.link.expired" (FailedPrecondition, 410);
    /// The relay cannot use this device's current push registration or deliver this notice.
    DevicePushRefused = "device.push.refused" (FailedPrecondition, 409);
    /// `device.statement.list`'s `after` is no statement of the caller's chain the control plane
    /// keeps.
    DeviceStatementNotFound = "device.statement.notFound" (NotFound, 404);
    /// A statement failed verification or the requested change no longer matches the chain.
    DeviceStatementRefused = "device.statement.refused" (InvalidArgument, 422);
    /// An expired preview, a live run or an unavailable checkout prevented a Git action.
    GitActionUnavailable = "git.action.unavailable" (FailedPrecondition, 409);
    /// A Generate, `git.commitMessage.generate` or `git.changeRequest.text.generate`, failed
    /// upstream for a passing cause (overloaded, rate-limited, a server error, a dropped stream,
    /// retries spent, the picked model gone, no valid structured output), in the provider's own
    /// words; send it again.
    GitGenerateFailed = "git.generateFailed" (Unavailable, 503);
    /// A Generate the provider refused by its own policy (`data.fields.reason` `providerRefused`,
    /// with the provider's own words); a diff larger than the model's window is read in passes and
    /// never refused.
    GitGenerateRefused = "git.generateRefused" (FailedPrecondition, 409);
    /// A host the person tried to add was not added, and nothing is saved.
    GitHostInvalid = "git.host.invalid" (InvalidArgument, 422);
    /// The review pane keeps its last view and reports a read failure after one retry.
    GitReadFailed = "git.readFailed" (Internal, 500);
    /// No pending publication or completed result exists for this session and review key.
    GitReviewNotFound = "git.review.notFound" (NotFound, 404);
    /// A newer read replaced a queued `highlight.read` for the same block on this connection.
    HighlightReadReplaced = "highlight.readReplaced" (Canceled, 409);
    /// The provider's account policy changed since the caller read it.
    MachineAccountSwitchingChanged = "machine.accountSwitching.changed" (Aborted, 409);
    /// Only Windows offers `machine.folder.list {top: true}` for drives and distributions.
    MachineFolderTopLevelNotOffered = "machine.folder.topLevel.notOffered" (InvalidArgument, 422);
    /// The computer's desktop could not supply its editor choices.
    MachineEditorListUnavailable = "machine.editorList.unavailable" (Unavailable, 503);
    /// A restored machine registered with a different identity key and must be linked again.
    MachineKeyChanged = "machine.keyChanged" (AlreadyExists, 409);
    /// The caller has no authority over the enrolled machine named by `machineId`.
    MachinePermissionDenied = "machine.permissionDenied" (PermissionDenied, 403);
    /// The machine tried to register or connect after the account switched Remote Control off.
    MachineRemoteControlOff = "machine.remoteControl.off" (FailedPrecondition, 409);
    /// Only a person at the machine can turn on Remote Control.
    MachineRemoteControlOnlyAtThisComputer =
        "machine.remoteControl.onlyAtThisComputer" (PermissionDenied, 403);
    /// The service could not reach the account to turn on Remote Control.
    MachineRemoteControlUnavailable = "machine.remoteControl.unavailable" (Unavailable, 503);
    /// The machine's wake helper could not be installed. Wake stays off.
    MachineWakeHelperInstallFailed = "machine.wakeHelper.installFailed" (FailedPrecondition, 409);
    /// Wake is off but a booking may remain or the helper could not be removed.
    MachineWakeHelperCleanupFailed = "machine.wakeHelper.cleanupFailed" (FailedPrecondition, 409);
    /// The daemon's stores of a server's bindings and receipts, or its receipt key, cannot be used,
    /// so every MCP change fails closed; `data.fields.cause` names why where it is known: the
    /// keychain's `locked` or `unavailable`, or `receiptKeyLost`, which a retry under the same
    /// idempotency key answers again.
    McpBindingStoreUnavailable = "mcp.bindingStoreUnavailable" (Unavailable, 503);
    /// The registry search could not leave this machine: it has no route to any of the
    /// registry's addresses or, where the registry's name does not resolve, to the internet.
    McpRegistryNoNetwork = "mcp.registry.noNetwork" (Unavailable, 503);
    /// A policy the provider applies keeps the server out of its sessions, so the sign-in, the
    /// write or the reconnect does nothing for it (`data.fields`:
    /// `McpServerBlockedByPolicyDetails`).
    McpServerBlockedByPolicy = "mcp.server.blockedByPolicy" (PermissionDenied, 403);
    /// The provider's own config does not load, so nothing was written and only an edit of the file
    /// fixes it; the message is the provider's words, with no config value (`data.fields`:
    /// `McpServerConfigFileInvalidDetails`).
    McpServerConfigFileInvalid = "mcp.server.configFileInvalid" (FailedPrecondition, 409);
    /// The submitted server configuration failed validation, or the provider refused the entry
    /// when the write reached it.
    McpServerConfigInvalid = "mcp.server.configInvalid" (InvalidArgument, 400);
    /// The binding's config could not be read, so nothing was read, changed or signed: no provider
    /// lists it and the part of its provider's config that may declare it could not be read, or
    /// the system refused access to the file that holds its entry (`data.fields`: `provider`,
    /// `scope` and `serverName`).
    McpServerConfigUnreadable = "mcp.server.configUnreadable" (FailedPrecondition, 409);
    /// A write to a provider's own configuration lost to a concurrent edit: a `user`-scope write's
    /// expected version was refused as stale, returned at once with no retry and carrying both
    /// version tokens so the caller can re-inspect; the provider's config file no longer holds
    /// what the daemon last read, so the edit is not written; or another writer changed the
    /// binding's entry since the daemon read it (`data.fields`: `provider`, `scope`, `serverName`,
    /// `reason` `staleVersion`, `configFileChanged` or `entryChanged`, and on `staleVersion`
    /// `expectedVersion` and `currentVersion`).
    McpServerConfigWriteConflict = "mcp.server.configWriteConflict" (Aborted, 409);
    /// An `mcp.server.*` change reused a `clientIdempotencyKey` with a request the daemon cannot
    /// match to the key's first one; what the key first answered is untouched, and the client sends
    /// the change again under a new key (`data.fields`: `provider`, `scope` and `serverName`).
    McpServerIdempotencyConflict = "mcp.server.idempotencyConflict" (InvalidArgument, 422);
    /// No server with the requested `(provider, scope, scopeRef, serverName)` binding exists in the
    /// unified inventory.
    McpServerNotFound = "mcp.server.notFound" (NotFound, 404);
    /// The server is off or not working, so it cannot answer a read of its resources.
    McpServerNotRunning = "mcp.server.notRunning" (FailedPrecondition, 409);
    /// The server or network was unreachable during discovery or registration, or the provider's
    /// flow failed to start for a passing cause; retry under a new key.
    McpServerSignInFailed = "mcp.server.signInFailed" (Unavailable, 503);
    /// The daemon cannot sign in to the server, or sign out of it (`data.fields`: `provider`,
    /// `scope`, `serverName` and `reason`, an `McpServerSignInUnsupportedReason`): it is not
    /// reached at an address, its sign-in settings name a metadata address that does not parse or
    /// is not `https:`, its address does not read, or it publishes no sign-in route or none the
    /// daemon can use.
    McpServerSignInUnsupported = "mcp.server.signInUnsupported" (Unimplemented, 422);
    /// The keychain refused to delete the server's sign-in, so it stays held and in use
    /// (`data.fields`: `provider`, `scope`, `serverName`, and the keychain's `cause`).
    McpServerSignOutFailed = "mcp.server.signOutFailed" (Unavailable, 503);
    /// A `fresh` verdict handed the plan off but a step after that did not finish; the plan stays
    /// handed off and the next `fresh` runs the unfinished steps again (`data.fields`:
    /// `PlanHandOffUnfinishedDetails`).
    PlanHandOffUnfinished = "plan.handOffUnfinished" (FailedPrecondition, 409);
    /// `plan.resolve` named a plan the daemon does not hold.
    PlanNotFound = "plan.notFound" (NotFound, 404);
    /// An address Preview will not open.
    PreviewAddressRefused = "preview.addressRefused" (InvalidArgument, 422);
    /// `preview.page.open`, `.navigate` or `.activate`, or `browser.site.signIn`, needed the
    /// headless browser and it cannot start here (`data.fields`: `BrowserChromiumCannotStart`).
    PreviewBrowserCannotStart = "preview.browser.cannotStart" (FailedPrecondition, 409);
    /// A device's paste, select all or cut for a menu that is no longer the page's current one.
    PreviewEditRefused = "preview.editRefused" (Aborted, 409);
    /// A device's answer to a folder picker named a file's path that is empty, absolute, holds an
    /// empty, `.` or `..` segment, or is missing, or main's download report named a file by
    /// anything but an id main minted.
    PreviewFilePathRefused = "preview.filePathRefused" (InvalidArgument, 422);
    /// `preview.mark.send` named a snapshot generation the daemon no longer holds for the page.
    PreviewMarkSnapshotNotHeld = "preview.mark.snapshotNotHeld" (NotFound, 404);
    /// A connection asked to be the page host, by `preview.page.stagingFolder.read` or its first
    /// `preview.page.target.report`, while another connection holds the role.
    PreviewPageHostAlreadyHeld = "preview.pageHost.alreadyHeld" (FailedPrecondition, 409);
    /// A screencast call named a page that is neither a page of the named session nor, with no
    /// session, the sign-in page.
    PreviewPageNotFound = "preview.page.notFound" (NotFound, 404);
    /// A forward or a `preview.portTicket.issue` named a port that is not on the shared list.
    PreviewPortNotShared = "preview.port.notShared" (PermissionDenied, 403);
    /// `preview.portShare.add` named a port already on the shared list.
    PreviewPortShareAlreadyExists = "preview.portShare.alreadyExists" (AlreadyExists, 409);
    /// The tunnel is missing, closed or not held by this connection.
    PreviewPortTunnelClosed = "preview.portTunnel.closed" (NotFound, 404);
    /// A receipt or a write was outside the port connection's retained range.
    PreviewPortTunnelOffsetInvalid = "preview.portTunnel.offsetInvalid" (FailedPrecondition, 409);
    /// Neither loopback address took a connection to the shared port.
    PreviewPortUnreachable = "preview.port.unreachable" (Unavailable, 503);
    /// A branch-name pattern refused at save, from `machine.settings.update` (`Every
    /// project`'s `Branch names`) or `project.branchPattern.update`, one rule for both.
    ProjectBranchPatternRefused = "project.branchPattern.refused" (InvalidArgument, 422);
    /// `project.clone.start` reused a `clientIdempotencyKey` with a differing request; the first
    /// clone is untouched (`data.fields`: `projectId` of the project the key first answered).
    ProjectCloneIdempotencyConflict = "project.clone.idempotencyConflict" (InvalidArgument, 422);
    /// `project.clone.start` refused before anything is fetched.
    ProjectCloneRefused = "project.clone.refused" (InvalidArgument, 422);
    /// `project.clone.start`, `project.clone.folder.read`, `project.clone.subscribe`,
    /// `project.clone.answer`, `project.clone.cancel` and `project.largeFile.pull` answered while
    /// the clone service is not running.
    ProjectCloneUnavailable = "project.clone.unavailable" (Unavailable, 503);
    /// An environment row's name refused at save, from `machine.settings.update` or
    /// `project.environment.update`.
    ProjectEnvironmentNameRefused = "project.environment.nameRefused" (InvalidArgument, 422);
    /// A project id that names no project this machine holds.
    ProjectNotFound = "project.notFound" (NotFound, 404);
    /// The account's plan allowance or credits are spent, shared by every provider call that spends
    /// from the account; `data.fields` carries the reset time when the provider gives one.
    ProviderAccountAllowanceExhausted = "provider.account.allowanceExhausted"
        (ResourceExhausted, 429);
    /// The keychain could not confirm deletion or cleanup. Sign-out reports the login outcome
    /// in `data.fields.signOutOutcome`. Removal keeps the account marked until the next start.
    /// `data.fields.cause` is `locked` or `unavailable`.
    ProviderAccountCredentialDestroyRefused = "provider.account.credentialDestroyRefused"
        (Unavailable, 503);
    /// The account's credential home is missing, unreadable, or structurally unusable.
    ProviderAccountCredentialHomeUnavailable = "provider.account.credentialHome.unavailable"
        (Unavailable, 503);
    /// The place the daemon keeps its secrets would not take the token, so registration refuses
    /// and the token is stored nowhere else. `data.fields.cause` is `locked` or `unavailable`, each
    /// drawn as the title `Token not saved` over its line: `Unlock the keychain, then try again.`
    /// for `locked`, and `Secrets cannot be used right now. See Settings › Runtime.` for
    /// `unavailable`, the same on every system.
    ProviderAccountCredentialSealRefused = "provider.account.credentialSealRefused"
        (Unavailable, 503);
    /// A concurrent `provider.account.current.update` lost the partial-unique-index race.
    ProviderAccountCurrentConflict = "provider.account.current.conflict" (Aborted, 409);
    /// The name given to an account added from a pasted token or API key repeats one of that
    /// provider's other account names, trimmed and compared by full Unicode case folding
    /// (`foldName`).
    ProviderAccountDisplayLabelTaken = "provider.account.displayLabelTaken" (AlreadyExists, 409);
    /// `provider.account.delete` refused because a run bound to the account is live or a workflow
    /// step waits on it.
    ProviderAccountInUse = "provider.account.inUse" (FailedPrecondition, 409);
    /// Every applicable source and destination already has an import receipt.
    ProviderAccountMemoryAlreadyImported = "provider.account.memory.alreadyImported"
        (FailedPrecondition, 409);
    /// The account's sign-in is gone or the provider refused it: `provider.account.current.update`
    /// named a known-dead target (its stored reading is `reauthRequired`, or its last limits read
    /// showed its provider sign-in gone), or a provider call such as a voice call needed a sign-in.
    ProviderAccountNotAuthenticated = "provider.account.notAuthenticated" (FailedPrecondition, 409);
    /// The referenced `providerAccountId` is not present in the registry (never registered, or
    /// removed after the reference was taken).
    ProviderAccountNotFound = "provider.account.notFound" (NotFound, 404);
    /// No account is registered for the requested provider.
    ProviderAccountNotRegistered = "provider.account.notRegistered" (FailedPrecondition, 409);
    /// The caller is neither this machine's own client nor a linked device: a session asked for a
    /// registry verb.
    ProviderAccountPermissionDenied = "provider.account.permissionDenied" (PermissionDenied, 403);
    /// Only accounts added with a pasted key or token can have a user-supplied name.
    ProviderAccountRenameRefused = "provider.account.renameRefused" (FailedPrecondition, 409);
    /// Another operation holds the account or a sign-in may still be using its browser callback.
    ProviderAccountSignInInFlight = "provider.account.signInInFlight" (FailedPrecondition, 409);
    /// Brokered sign-in was requested for a provider whose pinned flow emits neither an
    /// authorization URL nor a device code, so there is nothing the person could act on.
    ProviderAccountSignInUnsupported = "provider.account.signInUnsupported" (Unimplemented, 422);
    /// The registration-time status invocation, run on a pasted token, reported no signed-in mode,
    /// so the provider did not accept the token.
    ProviderAccountTokenNotAccepted = "provider.account.tokenNotAccepted" (InvalidArgument, 422);
    /// Requested capability is not supported by the driver.
    ProviderCapabilityUnsupported = "provider.capability.unsupported" (Unimplemented, 422);
    /// Nothing runnable sits at the command path the person typed.
    ProviderCommandPathNotRunnable = "provider.commandPath.notRunnable" (InvalidArgument, 422);
    /// A per-place provider call named a WSL distribution that runs on WSL 1, where no session
    /// runs, naming it (`data.fields`: `distro`).
    ProviderDistributionNeedsWsl2 = "provider.distributionNeedsWsl2" (FailedPrecondition, 409);
    /// A per-place provider call named a WSL distribution that is not on this computer, naming it
    /// (`data.fields`: `distro`).
    ProviderDistributionNotFound = "provider.distributionNotFound" (InvalidArgument, 422);
    /// An install or update targeted a place the provider ships no build for.
    ProviderNoBuildForSystem = "provider.noBuildForSystem" (FailedPrecondition, 409);
    /// No registered driver answers to this provider id.
    ProviderNotFound = "provider.notFound" (NotFound, 404);
    /// The provider's command is not installed, so a setting that needs it cannot be turned on:
    /// availability for new sessions, the shared terminal service, and the terminal plugin.
    ProviderNotInstalled = "provider.notInstalled" (FailedPrecondition, 409);
    /// A per-place provider call named a place on macOS or Linux, which offer none.
    ProviderPlaceNotOffered = "provider.place.notOffered" (InvalidArgument, 422);
    /// A per-place provider call named no place on a computer where a WSL 2 distribution is.
    ProviderPlaceRequired = "provider.place.required" (InvalidArgument, 422);
    /// An `agent.queueItem.create` send whose session's provider the daemon stopped restarting,
    /// and whose start for the send ended again, nothing being written (`data.fields`:
    /// `ProviderProcessEndedDetails`).
    ProviderProcessEnded = "provider.process.ended" (Unavailable, 503);
    /// `provider.update` named a row the provider's driver does not declare.
    ProviderRowNotFound = "provider.row.notFound" (NotFound, 404);
    /// `provider.update` asked to stop an action row that is not running in that place.
    ProviderRowNotRunning = "provider.row.notRunning" (FailedPrecondition, 409);
    /// `provider.update` asked to stop an action row whose running progress says it cannot stop.
    ProviderRowNotStoppable = "provider.row.notStoppable" (FailedPrecondition, 409);
    /// `provider.update` set a row to a value its declaration refuses: another kind, a choice not
    /// listed or unavailable, a none the row does not offer, text past its length, or a place on a
    /// row that is not set per place.
    ProviderRowValueInvalid = "provider.row.valueInvalid" (InvalidArgument, 422);
    /// `provider.standingRule.revoke` named a rule that taking out would leave its file one the
    /// provider refuses, or one that still makes the rule, so the file is left as it was.
    ProviderStandingRuleRevokeRefused =
        "provider.standingRule.revokeRefused" (FailedPrecondition, 409);
    /// `provider.standingRule.revoke` named a rule kept in a file the daemon never edits, the
    /// administrator's managed or system settings, so it still applies.
    ProviderStandingRuleUneditable = "provider.standingRule.uneditable" (FailedPrecondition, 409);
    /// Provider driver operation timed out.
    ProviderTimeout = "provider.timeout" (DeadlineExceeded, 504);
    /// Provider driver is currently unavailable.
    ProviderUnavailable = "provider.unavailable" (Unavailable, 503);
    /// An update offer no longer matches the selected command or release.
    ProviderUpdateOfferChanged = "provider.updateOfferChanged" (FailedPrecondition, 409);
    /// `question.resolve` was sent an answer its question cannot take, naming the question's page
    /// (`data.fields`: `page`) and why (`data.fields.reason`: `secretOnPlain`, `pathOnPlain`,
    /// `labelNotOffered`, `severalOnSingle`, `textOnChoice`, `notANumber`, `notAWholeNumber`,
    /// `notAFlag`, `skipOnRequired` or `fieldValueInvalid`).
    QuestionAnswerInvalid = "question.answerInvalid" (InvalidArgument, 422);
    /// `question.resolve` was sent answers that do not cover every question of the record.
    QuestionAnswersIncomplete = "question.answersIncomplete" (InvalidArgument, 422);
    /// `question.resolve` closed a question that is no tool server's form, which only an answer
    /// settles; nothing is sent and the question stays open.
    QuestionNotClosable = "question.notClosable" (FailedPrecondition, 409);
    /// `question.resolve` named a question the daemon does not hold.
    QuestionNotFound = "question.notFound" (NotFound, 404);
    /// `question.resolve` named a question the agent does not wait for, whose answer is a message
    /// sent through the queue.
    QuestionNotWaiting = "question.notWaiting" (FailedPrecondition, 409);
    /// `question.resolve` named a workflow wait's question no run the engine holds waits on: its
    /// run ended, or is not loaded yet; the answer is not taken and the question stays open.
    QuestionWaitNotHeld = "question.waitNotHeld" (FailedPrecondition, 409);
    /// `question.resolve` named a question that waits for its run to read running before it takes
    /// an answer.
    QuestionWaitingForRun = "question.waitingForRun" (FailedPrecondition, 409);
    /// Relay authentication failed.
    RelayAuthenticationFailed = "relay.authenticationFailed" (Unauthenticated, 401);
    /// A relay connection to the service upstream of it failed, or the relay could not be reached
    /// or gave no answer in time; `data.fields` is a `RelayConnectionFailedDetails`.
    RelayConnectionFailed = "relay.connectionFailed" (Unavailable, 502);
    /// The machine's forwarding object moved to another continent, so the relay closes the
    /// WebSocket with close code 4000 and a device reconnects through the negotiation's new answer.
    RelayForwardingObjectMoved = "relay.forwardingObject.moved" (Unavailable);
    /// A sign-in route of the relay refused a request over its rate limit.
    RelayRateLimited = "relay.rateLimited" (ResourceExhausted, 429);
    /// A request reached a sign-in route (sign-in, token refresh or device linking) with no source
    /// address the relay can count, so it is refused before anything is counted rather than counted
    /// in a bucket other callers share.
    RelaySourceAddressUnresolvable = "relay.sourceAddressUnresolvable" (InvalidArgument, 400);
    /// The machine refused a pinned relay whose key changed.
    RelaySpkiMismatch = "relay.spkiMismatch" (FailedPrecondition, 409);
    /// The resolved canonical root is already attached on this machine: a mount belongs to the
    /// machine, one per canonical root.
    RepoMountAlreadyAttached = "repoMount.alreadyAttached" (AlreadyExists, 409);
    /// Detach refused while an agent runs anywhere in the project, naming the running session
    /// (drawn `Busy: <session> is running in it`).
    RepoMountDetachConflict = "repoMount.detachConflict" (FailedPrecondition, 409);
    /// `repoMount.attach`, `machine.folder.list` or `project.clone.start` refused because the
    /// folder's WSL distribution runs on WSL 1, naming the distribution (`data.fields`: `distro`).
    RepoMountDistributionNeedsWsl2 = "repoMount.distributionNeedsWsl2" (FailedPrecondition, 409);
    /// `repoMount.attach`, `machine.folder.list` or `project.clone.start` refused because no WSL
    /// distribution of the folder's name is on this computer, naming the name (`data.fields`:
    /// `distro`).
    RepoMountDistributionNotFound = "repoMount.distributionNotFound" (InvalidArgument, 422);
    /// Git already manages the project folder. No initialization ran.
    RepoMountGitAlreadyInitialized = "repoMount.git.alreadyInitialized" (FailedPrecondition, 409);
    /// Git could not initialize the project. Its terminal message is the refusal message.
    RepoMountGitInitializeFailed = "repoMount.git.initializeFailed" (FailedPrecondition, 409);
    /// The mount is a chat's managed workspace, which only that chat binds and only its purge
    /// removes: another session's bind, any detach and a `session.workingFolder.update` of the chat
    /// are refused, writing nothing (`data.fields`: `repoMountId`).
    RepoMountManaged = "repoMount.managed" (FailedPrecondition, 409);
    /// Repo mount does not exist, or is no longer attached for a bind or a project `session.create`
    /// to name.
    RepoMountNotFound = "repoMount.notFound" (NotFound, 404);
    /// A picked folder lies outside the project's admitted roots.
    RepoMountOutsideTrustEnvelope = "repoMount.outsideTrustEnvelope" (InvalidArgument, 422);
    /// `repoMount.reattach` or `repoMount.move` refused, writing nothing, while an agent runs
    /// anywhere in the project.
    RepoMountReattachConflict = "repoMount.reattachConflict" (FailedPrecondition, 409);
    /// `repoMount.reattach` or `repoMount.move` refused, writing nothing.
    RepoMountReattachRefused = "repoMount.reattachRefused" (FailedPrecondition, 409);
    /// `repoMount.move` refused, writing nothing, because the picked folder does not hold the
    /// lost mount's repository; the screen attaches that folder as its own project instead.
    RepoMountRepositoryDiffers = "repoMount.repositoryDiffers" (FailedPrecondition, 409);
    /// A path's canonical repository root could not be resolved, or a folder a request named
    /// (a mount, a clone's parent) names no complete location, does not exist or cannot be read.
    RepoMountRootResolutionFailed = "repoMount.rootResolutionFailed" (InvalidArgument, 422);
    /// A call the client canceled with `$/cancelRequest` before the daemon reached its commit
    /// point.
    RequestCanceled = "request.canceled" (Canceled; RequestCanceled);
    /// The message is not a well-formed JSON-RPC envelope; over HTTP, a body that does not parse or
    /// carries no JSON content type.
    RequestEnvelopeInvalid = "request.envelopeInvalid" (InvalidArgument, 400; InvalidRequest);
    /// A control plane route called with an HTTP method it does not serve.
    RequestMethodNotAllowed = "request.methodNotAllowed" (InvalidArgument, 405);
    /// The request names a method the daemon does not register; no handler runs.
    RequestMethodNotFound = "request.methodNotFound" (Unimplemented, 404; MethodNotFound);
    /// The request's params failed the method's contract check, so no handler ran.
    RequestParamsInvalid = "request.paramsInvalid" (InvalidArgument, 422; InvalidParams);
    /// Per-request envelope-level `protocolVersion` field violates, the wrong JSON type, or fails
    /// the ISO 8601 `YYYY-MM-DD` shape.
    RequestProtocolVersionInvalid = "request.protocolVersion.invalid"
        (InvalidArgument, 400; InvalidRequest);
    /// The handler's result failed the method's result check: a daemon fault, never the client's.
    RequestResultInvalid = "request.resultInvalid" (Internal; InternalError);
    /// Session has already been closed and cannot be modified.
    SessionAlreadyClosed = "session.alreadyClosed" (FailedPrecondition, 409);
    /// A file `session.attachment.add` did not stage.
    SessionAttachmentRefused = "session.attachment.refused" (InvalidArgument, 422);
    /// A change the session's state does not take: a `provisioning` session is neither archived,
    /// closed nor converted, and a `purgeRequested` one, being deleted, takes no change.
    SessionChangeRefused = "session.changeRefused" (FailedPrecondition, 409);
    /// An undo names a checkpoint in an unreadable part of the session's log.
    SessionCheckpointDamaged = "session.checkpoint.damaged" (FailedPrecondition, 409);
    /// The undo point names no checkpoint of the session.
    SessionCheckpointNotFound = "session.checkpoint.notFound" (NotFound, 404);
    /// A later undo cut away the checkpoint's turn.
    SessionCheckpointSuperseded = "session.checkpoint.superseded" (FailedPrecondition, 409);
    /// A conversion stopped after the repository was attached.
    SessionConversionIncomplete = "session.conversion.incomplete" (Internal, 500);
    /// `session.convert` named a session that is not a chat, a chat with no managed workspace to
    /// convert (`data.fields.reason: noManagedWorkspace`), a `clientIdempotencyKey` another
    /// session's conversion holds (`reason: idempotencyKeyReused`), a folder other than the one a
    /// chat's stopped conversion copies into (`reason: conversionUnfinished`, with that
    /// conversion's `repoMountId`), or a folder outside the chat's place, which never changes
    /// (`reason: folderInAnotherPlace`, with the chat's `place`).
    SessionConversionRefused = "session.conversion.refused" (FailedPrecondition, 409);
    /// A save, Stop or interrupt changed the draft since the client's expected revision.
    SessionDraftRevisionStale = "session.draft.revisionStale" (Aborted, 409);
    /// The event or transcript cursor names no position in the session log.
    SessionEventCursorUnresolvable = "session.event.cursorUnresolvable" (InvalidArgument, 400);
    /// The provider refused a goal change. Its reason is in the fallbackAction field.
    SessionGoalNotApplied = "session.goal.notApplied" (FailedPrecondition, 409);
    /// The project already has a group with this name, ignoring case.
    SessionGroupNameTaken = "session.group.nameTaken" (AlreadyExists, 409);
    /// A chat cannot join a group, and a project session requires a group in its project.
    SessionGroupRefused = "session.group.refused" (InvalidArgument, 422);
    /// A write to a session whose history is degraded or damaged, at the wire for a call naming the
    /// session and at the append for any of its events (`data.fields`: `sessionId`, `recovery`).
    SessionHistoryDamaged = "session.history.damaged" (FailedPrecondition, 409);
    /// `session.link.remove` named a link the daemon wrote from an event (`started`, `copiedFrom`,
    /// `messaged`, `asked`, `mentioned`), which records what happened.
    SessionLinkNotRemovable = "session.link.notRemovable" (FailedPrecondition, 409);
    /// A send or steer started with /clear, /reset or /new, which reset a session in place.
    SessionMessageResetRefused = "session.message.resetRefused" (InvalidArgument, 422);
    /// The session's provider refused a message at its turn's start or as a steer as longer than
    /// its own limit, so none of it reached the conversation (`data.fields`:
    /// `SessionMessageTooLargeDetails`): a driver raises it to the queue, which hands the message
    /// back to the person.
    SessionMessageTooLarge = "session.message.tooLarge" (ResourceExhausted, 413);
    /// The provider declined the requested mode, leaving the current mode in place.
    SessionModeNotOffered = "session.mode.notOffered" (InvalidArgument, 422);
    /// Session does not exist.
    SessionNotFound = "session.notFound" (NotFound, 404);
    /// A permission level the session's provider, its account or its model cannot run, sent on
    /// `session.permissionLevel.update` or as `plan.resolve`'s `fresh.level`.
    SessionPermissionLevelNotOffered = "session.permissionLevel.notOffered" (InvalidArgument, 422);
    /// A write to a session the restart's recovery pass has not rebuilt yet, at the wire for a call
    /// naming the session and at the append for any of its events but the pass's own; retry
    /// (`data.fields`: `sessionId`).
    SessionRebuilding = "session.rebuilding" (Unavailable, 503);
    /// The requested recovery action does not apply to the named session.
    SessionRecoveryRefused = "session.recovery.refused" (FailedPrecondition, 409);
    /// An undo could not complete a step. Its reason identifies the failure.
    SessionRestoreFailed = "session.restore.failed" (FailedPrecondition, 409);
    /// The provider's conversation file is missing.
    SessionRestoreFileGone = "session.restore.fileGone" (FailedPrecondition, 409);
    /// The provider no longer holds the message the undo targets.
    SessionRestoreMessageMissing = "session.restore.messageMissing" (FailedPrecondition, 409);
    /// Raised by `session.reviewNote.update` and `session.reviewNote.add`.
    SessionReviewNoteNotFound = "session.reviewNote.notFound" (NotFound, 404);
    /// The cursor does not belong to the requested search or the search has expired.
    SessionSearchCursorUnresolvable = "session.search.cursorUnresolvable" (InvalidArgument, 400);
    /// The model refused a `session.sideQuestion.ask` question, so no answer lands (`data.fields`:
    /// `sessionId`, `sideQuestionId`, `cause`, the refusal as the provider gave it).
    SessionSideQuestionRefused = "session.sideQuestion.refused" (FailedPrecondition, 409);
    /// Adding the tag would put the session's tags over their response byte limit.
    SessionTagLimitReached = "session.tag.limitReached" (ResourceExhausted, 413);
    /// An `agent.queueItem.create` send to a session whose project folder now holds another
    /// repository, nothing being written (`data.fields`:
    /// `SessionWorkingFolderIdentityMismatchDetails`).
    SessionWorkingFolderIdentityMismatch = "session.workingFolder.identityMismatch"
        (FailedPrecondition, 409);
    /// A `session.file.search` whose session has no working folder in place, yet or any more,
    /// nothing being listed, a `session.workingFolder.update` whose session works in no folder any
    /// more, nothing being moved, or an `agent.queueItem.create` send to a session whose working
    /// folder is lost and cannot be rebuilt, nothing being written (`data.fields`:
    /// `SessionWorkingFolderMissingDetails`).
    SessionWorkingFolderMissing = "session.workingFolder.missing" (FailedPrecondition, 409);
    /// An `agent.queueItem.create` send to a session whose own worktree folder is gone and whose
    /// branch is gone too, so the tree cannot be rebuilt, nothing being written (`data.fields`:
    /// `SessionWorktreeBranchGoneDetails`).
    SessionWorktreeBranchGone = "session.worktree.branchGone" (FailedPrecondition, 409);
    /// The skill file cannot be opened.
    SkillFileUnreadable = "skill.fileUnreadable" (FailedPrecondition, 409);
    /// A create key already belongs to a different request.
    SkillIdempotencyConflict = "skill.idempotencyConflict" (InvalidArgument, 422);
    /// Another skill holds that folder name.
    SkillNameTaken = "skill.nameTaken" (AlreadyExists, 409);
    /// The skill name exceeds a selected provider's limit.
    SkillNameTooLong = "skill.nameTooLong" (InvalidArgument, 422);
    /// No skill holds the requested id.
    SkillNotFound = "skill.notFound" (NotFound, 404);
    /// The file is not UTF-8 text.
    SkillNotUtf8 = "skill.notUtf8" (FailedPrecondition, 409);
    /// A path is invalid or a picked skill is absent from the list.
    SkillPathRefused = "skill.pathRefused" (InvalidArgument, 422);
    /// A write to a skill was refused.
    SkillWriteRefused = "skill.writeRefused" (FailedPrecondition, 409);
    /// Unexpected internal error.
    SystemInternalError = "system.internalError" (Internal, 500; InternalError);
    /// System is undergoing maintenance.
    SystemMaintenance = "system.maintenance" (Unavailable, 503);
    /// `terminal.open` on a chat session, which is bound to a managed workspace and no repository
    /// and has no shell.
    TerminalChatUnsupported = "terminal.chatUnsupported" (FailedPrecondition, 409);
    /// `terminal.control.take`, a resize, a pane's appearance report or a close refused for the
    /// named shell because someone else holds it.
    TerminalControlHeldByOther = "terminal.control.heldByOther" (FailedPrecondition, 409);
    /// A write from a connection the shell's hold is not bound to.
    TerminalControlNotHeld = "terminal.control.notHeld" (FailedPrecondition, 409);
    /// A request naming a shell its session does not have: no shell by that terminal id, or another
    /// session's shell, which the refusal never tells apart.
    TerminalNotFound = "terminal.notFound" (NotFound, 404);
    /// `terminal.control.take` or `terminal.write` naming an output subscription that is not one
    /// the calling connection holds open from `terminal.output.subscribe` on the named shell: no
    /// such subscription, another connection's, or one to another shell, which the refusal never
    /// tells apart.
    TerminalOutputSubscriptionNotFound = "terminal.output.subscriptionNotFound" (NotFound, 404);
    /// A part of a paste that a change of holder or a refused part ended, its end mark written.
    TerminalPasteEnded = "terminal.paste.ended" (FailedPrecondition, 409);
    /// A part of a paste that an interrupt key cut, its end mark written.
    TerminalPasteInterrupted = "terminal.paste.interrupted" (FailedPrecondition, 409);
    /// A terminal write that found its connection's writes to that shell at their waiting limit.
    TerminalWriteLimitReached = "terminal.write.limitReached" (ResourceExhausted);
    /// A `transcript.body.read` offset that is no place to resume from: inside a character or past
    /// the body's end (`data.fields`: `offset`, `bodyLength`).
    TranscriptBodyOffsetInvalid = "transcript.body.offsetInvalid" (InvalidArgument, 422);
    /// A transcript read named a row the session does not hold: an anchor cursor or a row id at
    /// which no row of the session's transcript stands.
    TranscriptRowNotFound = "transcript.row.notFound" (NotFound, 404);
    /// Voice refused on a signed-in account whose sign-in kind its provider gives no voice
    /// (`data.fields`: `VoiceAccountNotEntitledDetails`).
    VoiceAccountNotEntitled = "voice.accountNotEntitled" (PermissionDenied, 403);
    /// The provider could not start the call `voice.call.start` asked for, for a passing reason:
    /// its realtime service or the network failed, or the call closed before its answer.
    VoiceCallStartFailed = "voice.call.startFailed" (Unavailable, 503);
    /// A start or clear did not match the prepared session and kind, or a subscriber no longer
    /// owns the requested operation.
    VoiceNotOn = "voice.notOn" (FailedPrecondition, 409);
    /// A full-tier Code step whose package install did not finish.
    WorkflowCodeInstallFailed = "workflow.code.installFailed" (Internal, 500);
    /// A Code step over its memory budget, 256 MiB per node by default and settable.
    WorkflowCodeOverBudget = "workflow.code.overBudget" (ResourceExhausted, 422);
    /// A start, or a node run, of a workflow version whose Code steps' packages are not locked.
    WorkflowCodePackagesNotLocked = "workflow.code.packagesNotLocked" (FailedPrecondition, 409);
    /// A workflow list or step cursor the daemon did not issue or that points past the end.
    WorkflowCursorUnresolvable = "workflow.cursorUnresolvable" (InvalidArgument, 400);
    /// An import whose schema version is unknown.
    WorkflowDefinitionImportSchemaUnknown = "workflow.definition.importSchemaUnknown"
        (InvalidArgument, 422);
    /// A workflow definition that does not exist.
    WorkflowDefinitionNotFound = "workflow.definition.notFound" (NotFound, 404);
    /// A saved or imported document the daemon's own re-check refuses.
    WorkflowDefinitionRefused = "workflow.definition.refused" (InvalidArgument, 422);
    /// A draft or its saved version changed before a guarded draft update.
    WorkflowDraftChanged = "workflow.draft.changed" (Aborted, 409);
    /// A form draft save or a form submit carrying a revision that is no longer current.
    WorkflowHumanFormRevisionStale = "workflow.humanForm.revisionStale" (Aborted, 409);
    /// The step or run is ineligible for a retry, a results post or a fix session.
    WorkflowInvalidTransition = "workflow.invalidTransition" (FailedPrecondition, 409);
    /// The kept values changed after the person reviewed them.
    WorkflowKeptValueChanged = "workflow.keptValue.changed" (Aborted, 409);
    /// A node run whose target is missing from the version's main flow.
    WorkflowNodeNotFound = "workflow.node.notFound" (NotFound, 404);
    /// An edge names a main or tool handle its node kind does not declare, blocking the run.
    WorkflowRunHandleUndeclared = "workflow.run.handleUndeclared" (FailedPrecondition, 409);
    /// A start, retry, rerun or node execution reused a `clientIdempotencyKey` with a different
    /// payload. Resending the original payload returns the original run unchanged.
    WorkflowRunIdempotencyConflict = "workflow.run.idempotencyConflict" (InvalidArgument, 422);
    /// A workflow or node run lacks a required input or supplies an invalid value.
    WorkflowRunInputRequired = "workflow.run.inputRequired" (InvalidArgument, 422);
    /// The daemon lacks the requested version of a node kind, blocking the run.
    WorkflowRunNodeKindUnavailable = "workflow.run.nodeKindUnavailable" (FailedPrecondition, 409);
    /// The run is ending or has ended. Repeating a successful cancel returns its first result.
    WorkflowRunNotCancelable = "workflow.run.notCancelable" (FailedPrecondition, 409);
    /// Cancel any unfinished run, including a parked one, before deleting it or its chain root.
    WorkflowRunNotDeletable = "workflow.run.notDeletable" (FailedPrecondition, 409);
    /// A workflow run that does not exist.
    WorkflowRunNotFound = "workflow.run.notFound" (NotFound, 404);
    /// A workflow or node run named a project in a session already bound to its repository.
    WorkflowRunProjectOnProjectSession = "workflow.run.projectOnProjectSession"
        (InvalidArgument, 422);
    /// A workflow or node run needs a provider sandbox but names no provider.
    WorkflowRunProviderRequired = "workflow.run.providerRequired" (InvalidArgument, 422);
    /// Frozen-definition re-pin refused: a step of the run is still in flight.
    WorkflowRunRepairAttemptInFlight = "workflow.run.repairAttemptInFlight"
        (FailedPrecondition, 409);
    /// The target version lacks a node that Resume would run again after a failure or stop.
    WorkflowRunRepairFailedNodeMissing = "workflow.run.repairFailedNodeMissing"
        (FailedPrecondition, 409);
    /// The target version lacks a completed node or can no longer reach it.
    WorkflowRunRepairVersionUnaccountable = "workflow.run.repairVersionUnaccountable"
        (FailedPrecondition, 409);
    /// A start, or a node run (`workflow.node.execute`), that names no project's repository.
    WorkflowRunRepositoryRequired = "workflow.run.repositoryRequired" (InvalidArgument, 422);
    /// `workflow.run.resume` refused because the run is parked on nothing a resume lifts: its
    /// only waits are on a person's answer or on its chain's question, which the answer lifts.
    WorkflowRunResumeAwaitsAnswer = "workflow.run.resumeAwaitsAnswer" (FailedPrecondition, 409);
    /// `workflow.run.resume` refused because the target run is not parked.
    WorkflowRunResumeNotParked = "workflow.run.resumeNotParked" (FailedPrecondition, 409);
    /// Workflow run start, or node run, refused by Cedar under `Action::"workflow::start"`, or
    /// whose principal could not be resolved: an agent's start or node run, or a run a trigger
    /// fires, judged when it fires with the person recorded as its starter.
    WorkflowRunStartDenied = "workflow.run.startDenied" (PermissionDenied, 403);
    /// `Retry from this step` refused while the source run is still going.
    WorkflowRunStillRunning = "workflow.run.stillRunning" (FailedPrecondition, 409);
    /// A full-tier Code step, or a shell step at the Sandboxed level, whose provider sandbox did
    /// not start.
    WorkflowSandboxUnavailable = "workflow.sandboxUnavailable" (Unavailable, 503);
    /// A secret name refused at save by its pattern.
    WorkflowSecretNameInvalid = "workflow.secret.nameInvalid" (InvalidArgument, 422);
    /// A secret name already in use, refused at save.
    WorkflowSecretNameTaken = "workflow.secret.nameTaken" (AlreadyExists, 409);
    /// A secret reference the keychain does not hold.
    WorkflowSecretNotFound = "workflow.secret.notFound" (NotFound, 404);
    /// The keychain is locked or unavailable.
    WorkflowSecretStoreUnavailable = "workflow.secret.storeUnavailable" (Unavailable, 503);
    /// A step key that does not exist in its run.
    WorkflowStepNotFound = "workflow.step.notFound" (NotFound, 404);
    /// A form submitted, an approval answered or a form read on a step that is no longer waiting.
    WorkflowStepNotWaiting = "workflow.step.notWaiting" (FailedPrecondition, 409);
    /// A `Run a command` step whose shell is none the engine writes a filled value's reference
    /// for; nothing runs.
    WorkflowStepShellUnknown = "workflow.step.shellUnknown" (FailedPrecondition, 422);
    /// A quick step's engine that could not be started: its thread, `rquickjs` runtime or context
    /// could not be created.
    WorkflowStepThreadFailed = "workflow.step.threadFailed" (Internal, 500);
    /// A step or a run cut by a time limit, read `failed · timed out`.
    WorkflowStepTimedOut = "workflow.step.timedOut" (DeadlineExceeded, 504);
    /// A `Run a command` step whose filled value, or whose environment as a whole, passes the
    /// system's bound or the shell's own, checked before the spawn so nothing runs.
    WorkflowStepValueTooLarge = "workflow.step.valueTooLarge" (ResourceExhausted, 422);
    /// A trigger that cannot be armed.
    WorkflowTriggerUnarmable = "workflow.trigger.unarmable" (FailedPrecondition, 409);
    /// A diff cannot compare versions of different workflows.
    WorkflowVersionDiffCrossWorkflow = "workflow.version.diffCrossWorkflow" (InvalidArgument, 422);
    /// A workflow version that does not exist.
    WorkflowVersionNotFound = "workflow.version.notFound" (NotFound, 404);
    /// A save against a stale definition version.
    WorkflowVersionStale = "workflow.version.stale" (Aborted, 409);
    /// An unknown webhook or a missing or incorrect token.
    WorkflowWebhookTokenMismatch = "workflow.webhookToken.mismatch" (Unauthenticated, 401);
    /// The webhook or token changed since the person opened or confirmed the control.
    WorkflowWebhookTokenStale = "workflow.webhookToken.stale" (Aborted, 409);
    /// A wire-initiated (pre-run) `workspace.executionRoot.prepare` for a `provisionedWorktree`
    /// omitted `branchName`: the slug rule's derivation inputs (queue-item summary / run id) exist
    /// only on the run-setup gate path, so wire prepares must carry the branch.
    WorkspaceBranchNameRequired = "workspace.branchNameRequired" (InvalidArgument, 400);
    /// A repo-bound run reached the setup gate with no resolved execution root for the workspace's
    /// selected mode and root preparation failed.
    WorkspaceExecutionRootUnresolved = "workspace.executionRoot.unresolved"
        (FailedPrecondition, 409);
    /// A worktree was requested for a chat's managed workspace or a project without Git.
    WorkspaceModeUnsupported = "workspace.modeUnsupported" (InvalidArgument, 422);
    /// Workspace does not exist.
    WorkspaceNotFound = "workspace.notFound" (NotFound, 404);
    /// Preparing the workspace failed due to an internal error.
    WorkspacePreparationFailed = "workspace.preparationFailed" (Internal, 500);
    /// The workspace's working root is unavailable.
    WorkspaceRootUnavailable = "workspace.rootUnavailable" (FailedPrecondition, 409);
    /// Caller-supplied branch name collides with a live checkout on the same mount.
    WorktreeBranchCollision = "worktree.branchCollision" (AlreadyExists, 409);
    /// Worktree creation failed (git error, filesystem error, or dynamic worktree unavailability at
    /// preparation time).
    WorktreeCreateFailed = "worktree.createFailed" (Internal, 500);
    /// Worktree does not exist.
    WorktreeNotFound = "worktree.notFound" (NotFound, 404);
    /// `worktree.restore` or `worktree.removed.delete` named a kept worktree that does not
    /// exist, such as one a put-back or deletion queued before it already removed.
    WorktreeRemovedNotFound = "worktree.removed.notFound" (NotFound, 404);
    /// `worktree.retire` with `discard: false` refused.
    WorktreeRetireConflict = "worktree.retireConflict" (FailedPrecondition, 409);
    /// `worktree.retire` with `discard: true` refused because the operating system refused the
    /// move-aside rename while a program outside the app holds a file in the worktree open.
    WorktreeRetireFolderHeld = "worktree.retireFolderHeld" (FailedPrecondition, 409);
    /// `worktree.retire` with `discard: true` refused because the move across volumes copied
    /// the tree whole to its kept place but could not remove the original completely.
    WorktreeRetireIncomplete = "worktree.retireIncomplete" (FailedPrecondition, 409);
}
