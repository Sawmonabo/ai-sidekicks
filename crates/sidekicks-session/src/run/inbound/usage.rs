//! Local accounting can follow a completed run or a transfer. The original payer
//! retains the request and every later price or attribution.

use sidekicks_contracts::event::session::SessionEvent;
use sidekicks_contracts::event::usage::UsageRunAttributedPayload;
use sidekicks_provider::run::delivery::InboundOutcome;
use sidekicks_store::database::statement::WriteStatement;
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventDraftError, SessionEventLinkage,
};

use super::{Attributed, InboundDispatchError, RunInboundDispatch};
use crate::usage_record::UsageFiling;

impl RunInboundDispatch {
    /// Keep the original payer's charge on this computer. Only metering and pricing
    /// can pass the transfer freeze, including every preceding account in the same write.
    /// Fails if attribution, validation or the append fails.
    pub(crate) async fn file_usage(
        &self,
        filing: UsageFiling<'_>,
    ) -> Result<InboundOutcome, InboundDispatchError> {
        let Attributed::Append(append) = self.attribute(filing.into_delivery())? else {
            return Err(SessionEventDraftError::InvalidUsage.into());
        };
        self.append(*append, SessionEventDraft::local_usage).await
    }

    /// Commit the record's first run assignment with its matching sighting, or neither.
    /// Fails if the guard no longer holds, validation fails or the row cannot be appended.
    pub(crate) async fn attribute_usage(
        &self,
        assignment: UsageRunAttributedPayload,
        guard: WriteStatement,
        mark: WriteStatement,
    ) -> Result<(), InboundDispatchError> {
        let draft = SessionEventDraft::local_usage(
            assignment.session_id,
            &SessionEvent::UsageRunAttributed(assignment),
        )?;
        let linkage = SessionEventLinkage {
            transactional_prelude: vec![guard, mark],
            ..SessionEventLinkage::default()
        };
        self.appender.append(draft, linkage).await?;
        Ok(())
    }
}
