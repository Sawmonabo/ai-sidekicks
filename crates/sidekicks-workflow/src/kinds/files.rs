//! File and data steps use the engine's per-item dispatch, including expression evaluation,
//! lineage and the node's error policy. File bytes stay in the artifact store.

mod ingest_artifacts;
mod parse;
pub(crate) mod read;
mod save_artifact;
mod template;
pub(crate) mod write;

use std::io::{self, Read};
use std::path::{Component, Path};
use tokio_util::io::SyncIoBridge;
use tokio_util::sync::CancellationToken;

use serde_json::Value;

use super::items::{
    Items, Parameters, attach, check_running, data_item, failed, item_kind, publish, text,
};
use super::{NodeKind, StepContext, StepFailure};
use crate::engine::ports::artifacts::ArtifactStream;

/// The file and data kinds and the output that saves a file for the run's result.
pub(super) fn kinds() -> [NodeKind; 6] {
    [
        read::kind(),
        write::kind(),
        ingest_artifacts::kind(),
        parse::kind(),
        template::kind(),
        save_artifact::kind(),
    ]
}

fn path(params: &Parameters) -> Result<&Path, StepFailure> {
    let path = text(params, "path", "")?;
    if path.trim().is_empty() {
        return Err(failed("A path is required."));
    }
    let path = Path::new(path);
    if path.components().any(|part| part == Component::ParentDir) {
        return Err(failed("A file path cannot contain a parent folder (..)."));
    }
    Ok(path)
}

fn rendered(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), str::to_owned)
}

// The blocking readers stop at chunk boundaries, even inside a large CSV cell.
fn read_source(source: ArtifactStream, cancel: CancellationToken) -> impl Read {
    Source {
        stream: SyncIoBridge::new(source.reader),
        cancel,
        remaining: source.size,
    }
}

struct Source<Reader> {
    stream: Reader,
    cancel: CancellationToken,
    remaining: u64,
}

impl<Reader: Read> Read for Source<Reader> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("The file read was canceled."));
        }
        let length = self.stream.read(buffer)?;
        self.remaining = self
            .remaining
            .checked_sub(length as u64)
            .ok_or_else(|| io::Error::other("The source grew while being read."))?;
        if length == 0 && self.remaining > 0 && !buffer.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "The source ended early.",
            ));
        }
        Ok(length)
    }
}
