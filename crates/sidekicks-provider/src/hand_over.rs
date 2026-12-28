//! Hand-over: carrying a conversation to another provider, account or session. The canonical
//! transcript folds a run's logged events into ordered turns, rebuilt from the session log on every
//! call; the session transcript hands every run's turns on as it reads them; the transform pipeline
//! makes them portable; the brief frames them around the old provider's summary and sends it once
//! into the new session.

use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_platforms::Spawner;
use sidekicks_workspace::wsl::distribution_place;

use crate::driver::ProviderDescriptor;
use crate::wsl::{GuestTarget, prepare_home};

pub mod brief;
pub mod canonical_transcript;
pub mod session_transcript;
pub(crate) mod transform_pipeline;

/// The planning transcript retained with the receiving session.
pub const PLANNING_TRANSCRIPT_FILE_NAME: &str = "planning-transcript.txt";

/// A resumed lead's local reference to its original planning conversation.
#[derive(Clone, PartialEq, Eq)]
pub struct PlanningTranscript(String);

impl PlanningTranscript {
    /// Quote the verified provider path as data. Reject paths that cannot round-trip as text.
    pub fn new(path: &Path) -> io::Result<Self> {
        let quoted = serde_json::to_string(path).map_err(io::Error::other)?;
        Ok(Self(format!(
            "The planning conversation transcript for this session is now at {quoted} \
             (JSON path string). This replaces its earlier location."
        )))
    }

    /// The path correction alone, without the plan or transcript contents.
    pub fn context(&self) -> &str {
        &self.0
    }
}

/// Resolve a retained transcript in the receiving provider's filesystem.
/// Refuse a missing guest or mount without starting it or using a host address.
pub async fn transcript_path(
    data_folder: &Path,
    path: &Path,
    spawner: &Spawner,
    provider: &ProviderDescriptor,
    place: Option<&Place>,
) -> io::Result<PathBuf> {
    let Some(distribution) = distribution_place(place) else {
        return Ok(path.to_owned());
    };
    let home = prepare_home(spawner, GuestTarget::Running(distribution), provider, None).await?;
    home.mounted_path(data_folder, path)
}
