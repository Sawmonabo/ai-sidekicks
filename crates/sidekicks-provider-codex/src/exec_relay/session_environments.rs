//! Each session's own environments on the relay: its conversation's, which its turns name, and its
//! copies', which a side question's or a hand-over's read-only copy of it names. Each is admitted
//! by a token of its own and added on the service at its first ask after each start of the
//! service, so a connection's environment, read at its handshake as the typed environment its
//! token was admitted for, tells which session it serves and whether it is a copy's. A session
//! holds at most these two per start of its service; its close retires both tokens and closes the
//! connections they admitted, and an environment held for a copy of a session at rest, whose close
//! already ran, or for a start that failed, is retired once let go.

use std::sync::Arc;

use sidekicks_contracts::agent::definition::AgentId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::agent_run::AgentRunSettings;
use sidekicks_std::mutex_lock::lock;

use crate::app_server_protocol::ENVIRONMENT_ADD_METHOD;
use crate::exec_relay::{CODEX_RELAY_ENVIRONMENT_ID, CodexExecRelay};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::transport::connection::CodexAppServerConnection;

/// The live conversation or copy authorized on this connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum SessionEnvironmentKind {
    /// The session's conversation's, its helpers' included.
    Conversation,
    /// An agent's own relay token and connections, retired with the agent's thread.
    Agent(AgentId),
    /// A read-only copy's of the session's conversation, a side question's or a hand-over's.
    Copy,
}

/// One environment of a session on the relay; its id is composed from both members, so a session
/// has one environment of each kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct SessionEnvironment {
    /// The session.
    pub(crate) session_id: SessionId,
    /// Which of the session's environments it is.
    pub(crate) kind: SessionEnvironmentKind,
}

/// A session's environment added for one holder and retired once dropped unless kept: a copy of
/// a session at rest, whose close already ran, or a session's start until its conversation is
/// established.
pub(crate) struct HeldSessionEnvironment {
    relay: Arc<CodexExecRelay>,
    environment: SessionEnvironment,
    /// The id the holder's thread and turns name.
    pub(crate) environment_id: String,
    is_kept: bool,
}

impl SessionEnvironment {
    /// The same environment for each turn of this conversation and all its native helpers.
    pub(crate) fn conversation(session_id: SessionId, agent: Option<&AgentRunSettings>) -> Self {
        let kind = agent.map_or(SessionEnvironmentKind::Conversation, |settings| {
            SessionEnvironmentKind::Agent(settings.agent_id)
        });
        Self { session_id, kind }
    }

    /// The id `environment/add` and each turn name the environment by.
    pub(crate) fn environment_id(&self) -> String {
        match self.kind {
            SessionEnvironmentKind::Conversation => {
                format!("{CODEX_RELAY_ENVIRONMENT_ID}-{}", self.session_id)
            }
            SessionEnvironmentKind::Agent(agent_id) => {
                format!(
                    "{CODEX_RELAY_ENVIRONMENT_ID}-{}-{agent_id}",
                    self.session_id
                )
            }
            SessionEnvironmentKind::Copy => {
                format!("{CODEX_RELAY_ENVIRONMENT_ID}-{}-copy", self.session_id)
            }
        }
    }
}

impl CodexExecRelay {
    /// The id of `environment`, admitted by a token of its own and added on `connection` at its
    /// first ask since the service's start; an ask while that add is under way waits for it.
    /// Fails as the token's mint or the add fails, and with `CodexError::Transport` when the
    /// service restarted or the session closed while it was added; each failure retires the token
    /// the add minted, so the next ask adds it afresh.
    pub(crate) async fn add_session_environment(
        &self,
        connection: &CodexAppServerConnection,
        environment: SessionEnvironment,
    ) -> Result<String, CodexError> {
        let environment_id = environment.environment_id();
        let added = Arc::clone(
            lock(&self.session_environments)
                .entry(environment)
                .or_default(),
        );
        added
            .get_or_try_init(|| async {
                let params = self.environment(Some(environment))?;
                let token = params.auth_bearer_token.clone().unwrap_or_default();
                let sent = connection.request(ENVIRONMENT_ADD_METHOD, &params).await;
                // Read once the add answered: a start or a close meanwhile let go of this ask.
                let is_kept = lock(&self.session_environments)
                    .get(&environment)
                    .is_some_and(|kept| Arc::ptr_eq(kept, &added));
                match (sent, is_kept) {
                    (Ok(_reply), true) => Ok(()),
                    (Err(error), _is_kept) => {
                        self.retire_token(&token);
                        Err(error)
                    }
                    (Ok(_reply), false) => {
                        self.retire_token(&token);
                        Err(CodexError::Transport {
                            detail: "The Codex service restarted or the session closed while \
                                     its environment was added."
                                .to_owned(),
                            cause: None,
                        })
                    }
                }
            })
            .await?;
        Ok(environment_id)
    }

    /// Retires both of `session_id`'s tokens, closes the connections they admitted and forgets
    /// that its environments were added.
    pub(super) fn retire_session_environments(&self, session_id: SessionId) {
        for kind in [
            SessionEnvironmentKind::Conversation,
            SessionEnvironmentKind::Copy,
        ] {
            self.retire_session_environment(SessionEnvironment { session_id, kind });
        }
    }

    /// Retires `environment`'s token, so no later connection presents it, closes the connections it
    /// admitted, since Codex removes no environment and would hold them idle, and forgets that it
    /// was added.
    pub(crate) fn retire_session_environment(&self, environment: SessionEnvironment) {
        lock(&self.session_environments).remove(&environment);
        let environment_id = environment.environment_id();
        if let Some(endpoint) = lock(&self.endpoint).as_ref() {
            endpoint.retire(&environment_id);
        }
        if let Some(executor) = lock(&self.executor).as_ref() {
            executor.close_environment(&environment_id);
        }
    }

    // Retires `token`, one add's own, where the relay listens.
    fn retire_token(&self, token: &str) {
        if let Some(endpoint) = lock(&self.endpoint).as_ref() {
            endpoint.retire_token(token);
        }
    }
}

impl HeldSessionEnvironment {
    /// Keeps the environment for the session past this hold, for its close to retire.
    pub(crate) fn keep(mut self) {
        self.is_kept = true;
    }
}

impl Drop for HeldSessionEnvironment {
    fn drop(&mut self) {
        if !self.is_kept {
            self.relay.retire_session_environment(self.environment);
        }
    }
}

/// The id of `environment` on `service`'s relay, added on `connection` at its first ask since the
/// service's start. Fails with `CodexError::Transport` when the service has no relay, and as
/// [`CodexExecRelay::add_session_environment`] fails.
pub(crate) async fn add_codex_session_environment(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    environment: SessionEnvironment,
) -> Result<String, CodexError> {
    require_relay(service)?
        .add_session_environment(connection, environment)
        .await
}

/// `environment` on `service`'s relay, added on `connection` as [`add_codex_session_environment`]
/// adds it, and retired once the hold is dropped unless kept. Fails as that add fails.
pub(crate) async fn hold_codex_session_environment(
    service: &CodexService,
    connection: &CodexAppServerConnection,
    environment: SessionEnvironment,
) -> Result<HeldSessionEnvironment, CodexError> {
    let relay = require_relay(service)?;
    let environment_id = relay
        .add_session_environment(connection, environment)
        .await?;
    Ok(HeldSessionEnvironment {
        relay,
        environment,
        environment_id,
        is_kept: false,
    })
}

// `service`'s relay, which every service a session runs on makes at its start. Fails with
// `CodexError::Transport` for one that holds none.
fn require_relay(service: &CodexService) -> Result<Arc<CodexExecRelay>, CodexError> {
    service.exec_relay().ok_or_else(|| CodexError::Transport {
        detail: "The Codex service has no relay for its commands.".to_owned(),
        cause: None,
    })
}
