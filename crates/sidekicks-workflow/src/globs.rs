//! The same bounded glob matcher selects paths for file watches and file reads.

use rquickjs::{CatchResultExt as _, Context, Function, Runtime};
use serde::Deserialize;
use std::path::Path;
use std::time::Duration;

const GLOBS: &str = include_str!("../../sidekicks-daemon/js/dist/workflow-globs.mjs");

/// How many paths one matcher invocation can accept.
pub(crate) const BATCH: usize = 1024;

/// A single glob, or a list supplied by an expression.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum Patterns {
    /// A single pattern.
    One(String),
    /// Several patterns.
    Many(Vec<String>),
}

impl Patterns {
    /// A list for the matcher, using the caller's default only when the parameter is absent.
    pub(crate) fn list(patterns: Option<Self>, default: &str) -> Vec<String> {
        match patterns {
            Some(Self::One(pattern)) => vec![pattern],
            Some(Self::Many(patterns)) => patterns,
            None => vec![default.to_owned()],
        }
    }
}

/// The relative file name in the matcher's slash-separated spelling.
pub(crate) fn glob_path(path: &Path) -> String {
    path.iter()
        .map(|part| part.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Selects relative paths in order on the blocking pool. Fails on invalid patterns or if the
/// matcher exceeds its time or memory budget.
pub(crate) fn matches(patterns: &[String], paths: &[String]) -> Result<Vec<bool>, String> {
    let runtime = Runtime::new().map_err(|error| error.to_string())?;
    runtime.set_memory_limit(16 * 1024 * 1024);
    let deadline = std::time::Instant::now() + Duration::from_secs(1);
    runtime.set_interrupt_handler(Some(Box::new(move || std::time::Instant::now() > deadline)));
    let context = Context::full(&runtime).map_err(|error| error.to_string())?;
    context.with(|context| {
        context
            .eval::<(), _>(GLOBS)
            .catch(&context)
            .map_err(|error| error.to_string())?;
        let select: Function<'_> = context
            .globals()
            .get("selectPaths")
            .map_err(|error| error.to_string())?;
        select
            .call((patterns.to_vec(), paths.to_vec()))
            .catch(&context)
            .map_err(|error| error.to_string())
    })
}
