//! A completed tool call commits its links together. The provider already records the tool row.

use std::sync::Arc;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_provider::callback_tools::host::{
    CallbackToolActivityDisposition, CallbackToolActivityRecord, CallbackToolActivitySink,
    CallbackToolPortError,
};

use sidekicks_session::links::recorded::{RecordedSessionLink, recorded_session_link_statement};
use sidekicks_session::related::ranking::SessionRelatedRanking;
use sidekicks_store::database::writer::DatabaseWriter;

/// Records completed calls' links and logs the outcome of each call.
pub(crate) struct CallbackToolActivityLog {
    /// Commits all links from one call in the same transaction.
    pub(crate) writer: Arc<DatabaseWriter>,
    /// Refreshes the affected related-session lists once committed.
    pub(crate) ranking: Arc<SessionRelatedRanking>,
}

impl CallbackToolActivitySink for CallbackToolActivityLog {
    fn record<'a>(
        &'a self,
        record: &'a CallbackToolActivityRecord,
    ) -> BoxFuture<'a, Result<(), CallbackToolPortError>> {
        let disposition: &'static str = record.disposition.into();
        let approval_basis: Option<&'static str> = record.approval_basis.map(Into::into);
        match record.disposition {
            CallbackToolActivityDisposition::Completed => tracing::info!(
                session_id = %record.session_id,
                run_id = %record.run_id,
                tool = record.tool_name.as_str(),
                tool_call_id = record.tool_call_id.as_str(),
                disposition,
                approval_basis,
                "a call to one of the daemon's own tools settled"
            ),
            CallbackToolActivityDisposition::DeniedByPolicy
            | CallbackToolActivityDisposition::DeniedNoSeam
            | CallbackToolActivityDisposition::FailedUnknownTool
            | CallbackToolActivityDisposition::FailedInvalidArguments
            | CallbackToolActivityDisposition::FailedSupersededBinding
            | CallbackToolActivityDisposition::FailedInExecution => tracing::warn!(
                session_id = %record.session_id,
                run_id = %record.run_id,
                tool = record.tool_name.as_str(),
                tool_call_id = record.tool_call_id.as_str(),
                disposition,
                approval_basis,
                "a call to one of the daemon's own tools settled"
            ),
        }
        async move {
            if !record.session_links.is_empty() {
                let at = WireInstant::now();
                let statements = record
                    .session_links
                    .iter()
                    .map(|link| {
                        recorded_session_link_statement(&RecordedSessionLink {
                            source_session_id: link.source_session_id,
                            target_session_id: link.target_session_id,
                            kind: link.kind,
                            occurred_at: at.as_str().to_owned(),
                        })
                    })
                    .collect();
                self.writer.write(statements).await?;
                self.ranking.rescore_around(
                    record
                        .session_links
                        .iter()
                        .flat_map(|link| [link.source_session_id, link.target_session_id]),
                );
            }
            Ok(())
        }
        .boxed()
    }
}
