//! A single durable outcome for a Git act, even when a direct action and the folder
//! watch both observe the same update. The correlation lookup uses the event log index.
//! The write guard and the append commit together under the existing session writer.

use std::borrow::Cow;
use std::sync::LazyLock;

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::event::registry::SessionEventType;
use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::version::EVENT_FIELD_MAX_LEN;
use sidekicks_contracts::git::hosting::{ChangeRequestIdentity, GitHostKind};
use sidekicks_contracts::git::local::GitSettledPayload;
use sidekicks_contracts::git::shared::{ChangeRequestNumber, HostingAddress};
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_store::database::schema::SESSION_EVENTS_TABLE;
use sidekicks_store::database::statement::{StatementBindings, WriteStatement, text_binding};
use sidekicks_store::events::session::appender::{
    SessionEventAppender, SessionEventDraft, SessionEventEmitError, SessionEventLinkage,
};

static UNRECORDED: LazyLock<String> = LazyLock::new(|| {
    format!(
        "SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM {SESSION_EVENTS_TABLE}
      WHERE correlation_id=@receipt AND type='{}')",
        SessionEventType::GitSettled.as_str()
    )
});

/// A confirmed outcome and, where two readers can see it, the identity of the Git receipt.
pub struct Settlement {
    session: SessionId,
    payload: GitSettledPayload,
    correlation: Option<FreeFormText<EVENT_FIELD_MAX_LEN>>,
}

impl Settlement {
    /// A direct command or refusal without a second observer.
    pub fn direct(session: SessionId, payload: GitSettledPayload) -> Self {
        Self {
            session,
            payload,
            correlation: None,
        }
    }

    /// Both a direct Ship command and a verified tool result use the host's
    /// canonical URL, so a replay cannot append a second opened row.
    pub fn opened(
        session: SessionId,
        mount: RepoMountId,
        host_kind: GitHostKind,
        request_number: ChangeRequestNumber,
        request_url: HostingAddress,
        run_id: Option<RunId>,
    ) -> Self {
        let url = ChangeRequestIdentity::from_url(&request_url).map_or_else(
            || request_url.0.as_str().to_owned(),
            |id| id.url.0.as_str().to_owned(),
        );
        Self::direct(
            session,
            GitSettledPayload::PullRequestOpened {
                session_id: session,
                host_kind,
                request_number,
                request_url,
                run_id,
            },
        )
        .identified(mount, &["request", session.text().as_str(), &url])
    }

    /// Correlate by the repository and actual update. A branch alone is shared by many acts.
    pub(crate) fn identified(mut self, mount: RepoMountId, facts: &[&str]) -> Self {
        let mut hash = Sha256::new();
        hash.update(mount.text().as_str().as_bytes());
        for field in facts {
            hash.update([0]);
            hash.update(field.as_bytes());
        }
        self.correlation = Some(
            FreeFormText::new(format!(
                "git:{}",
                base16ct::lower::encode_string(&hash.finalize())
            ))
            .expect("the Git receipt is a short hex digest"),
        );
        self
    }

    /// Append once under any checkout guards. A repeated receipt is already durable.
    /// Returns false if another observer published first and no guards were applied.
    /// A refused ownership guard, draft or append fails the caller.
    pub async fn publish(
        self,
        appender: &SessionEventAppender,
        mut guards: Vec<WriteStatement>,
    ) -> Result<bool, SessionEventEmitError> {
        let draft =
            SessionEventDraft::of_session(self.session, &SessionEvent::GitSettled(self.payload))?;
        let identified = self.correlation.is_some();
        if let Some(receipt) = &self.correlation {
            guards.insert(
                0,
                WriteStatement {
                    sql: Cow::Borrowed(UNRECORDED.as_str()),
                    bindings: StatementBindings::Named(vec![text_binding(
                        "@receipt",
                        receipt.as_str(),
                    )]),
                    expected_row_count: Some(1),
                },
            );
        }
        let linkage = SessionEventLinkage {
            correlation_id: self.correlation,
            transactional_prelude: guards,
            ..SessionEventLinkage::default()
        };
        match appender.append(draft, linkage).await {
            Ok(_) => Ok(true),
            Err(error) if identified && error.refused_statement_index() == Some(0) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
}
