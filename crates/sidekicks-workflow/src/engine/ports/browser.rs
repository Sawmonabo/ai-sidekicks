//! The browser choice belongs to a run. Resolving it opens no tab or process until a step asks.

use std::sync::Arc;

use futures::future::BoxFuture;
use serde_json::{Map, Value};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::workflow::run::id::WorkflowRunId;

use super::PortError;

/// The session's managed browser, shared with Preview.
pub trait WorkflowBrowser: Send + Sync {
    /// What the machine's default resolves to when a new run starts.
    fn sandboxed_by_default(&self) -> bool;

    /// A lazy handle for the run, stable across every item, step and resumed turn.
    fn page(
        &self,
        session: SessionId,
        run: WorkflowRunId,
        sandboxed: bool,
    ) -> Arc<dyn WorkflowPage>;
}

/// A single page. Dropping a pending call cancels its wait and any further input.
pub trait WorkflowPage: Send + Sync {
    /// Loads the address and waits for a page milestone or selector.
    fn open<'a>(&'a self, url: &'a str, wait_for: &'a str) -> BoxFuture<'a, Result<(), PortError>>;

    /// Extracts one record per matching element, with fields relative to that match.
    fn extract<'a>(
        &'a self,
        selector: &'a str,
        fields: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<Vec<Value>, PortError>>;

    /// Captures PNG bytes to store with the step.
    fn screenshot(&self, full_page: bool) -> BoxFuture<'_, Result<Vec<u8>, PortError>>;

    /// Interacts with an element on the same page.
    fn act<'a>(
        &'a self,
        selector: &'a str,
        action: PageAction<'a>,
    ) -> BoxFuture<'a, Result<(), PortError>>;
}

/// Input the browser delivers after resolving the selector.
pub enum PageAction<'a> {
    /// Press and release the primary mouse button.
    Click,
    /// Replace the field's text.
    Type(&'a str),
    /// Submit the element's form with validation.
    Submit,
}

#[cfg(test)]
impl WorkflowBrowser for super::RefusingPorts {
    fn sandboxed_by_default(&self) -> bool {
        false
    }

    fn page(&self, _: SessionId, _: WorkflowRunId, _: bool) -> Arc<dyn WorkflowPage> {
        Arc::new(Self)
    }
}

#[cfg(test)]
impl WorkflowPage for super::RefusingPorts {
    fn open<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }

    fn extract<'a>(
        &'a self,
        _: &'a str,
        _: &'a Map<String, Value>,
    ) -> BoxFuture<'a, Result<Vec<Value>, PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }

    fn screenshot(&self, _: bool) -> BoxFuture<'_, Result<Vec<u8>, PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }

    fn act<'a>(&'a self, _: &'a str, _: PageAction<'a>) -> BoxFuture<'a, Result<(), PortError>> {
        Box::pin(async { Err(super::REFUSED_PORT_CALL.into()) })
    }
}
