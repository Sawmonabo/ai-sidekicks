//! A fork's only cleanup authority is its own receipt, never a purge of the conversation.
//! The host owns retention and the live process check. The original disk owns publication.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::session::ownership::ConversationWriter;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::account::errors::ProviderAccountRegistryError;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::session_control::CopiedPrompts;
use sidekicks_provider::driver::session_messages::WriterRead;
use sidekicks_provider::left_conversations::retained_conversation;
use sidekicks_provider::wsl::GuestHome;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::database::connection::read_pool::ReadLength;
use tokio::sync::watch;
use uuid::Uuid;

use super::{check_session_id, find_claude_conversation_file};
use crate::DESCRIPTOR;
use crate::lifecycle::internal;
use crate::session::conversation_home::check_local_home;
use crate::session::distribution::Request;
use crate::session::establishment::spawn_sources::ClaudeSpawnSources;

mod publication;
mod rewrite;

static OWNER: LazyLock<Uuid> = LazyLock::new(mint_uuid_v7);

/// Both identities are minted on the host, including for a running guest.
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct Claim {
    owner: Uuid,
    native: Uuid,
}

/// A guest returns only the claim and byte proof. The receiving host
/// reads the verified prompt ids from that exact copy without a wire-size map.
#[derive(Serialize, Deserialize)]
pub(crate) enum CopyReply {
    /// A publication checked against the receipt on its own disk.
    Published {
        /// The host's claim on the published transcript.
        claim: Claim,
        /// Digest of the published bytes, checked again when reading the copy.
        digest: [u8; 32],
        /// Original and copied prompt ids recovered on the receiving host.
        #[serde(skip)]
        prompts: CopiedPrompts,
    },
    /// The existing receipt or its settlement.
    Receipt(Option<Claim>),
}

impl CopyReply {
    fn receipt(self) -> Result<Option<Claim>, DriverError> {
        match self {
            Self::Receipt(claim) => Ok(claim),
            Self::Published { .. } => Err(internal(io::Error::from(io::ErrorKind::InvalidData))),
        }
    }
}

/// All paths are native to the original disk.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Source {
    home: PathBuf,
    native: String,
}

/// The inclusive point in the original native transcript.
#[derive(Serialize, Deserialize)]
pub(crate) enum Cut {
    /// Keep this exact row.
    Entry(String),
    /// Keep this prompt and the rest of its turn.
    Turn(String),
}

/// A file operation on the original disk, including when reached through WSL.
#[derive(Serialize, Deserialize)]
pub(crate) enum Operation {
    /// Verify the cut and publish an exclusively created copy.
    Publish {
        /// The owner and native identity reserved for this copy.
        claim: Claim,
        /// The last row or turn to include.
        through: Cut,
        /// The title to record in the copied transcript.
        title: String,
    },
    /// Look up the one receipt for this exact source.
    Pending,
    /// Retire the receipt and, only for an unclaimed fork, its unchanged copy.
    Settle {
        /// The exact publication whose receipt can be retired.
        claim: Claim,
        /// Whether the new binding has claimed the copy.
        keep: bool,
    },
}

/// A copied transcript must not appear in the import picker before it has a binding.
pub(super) async fn pending(home: &Path, source: &str, native: &str) -> io::Result<bool> {
    check_session_id(source)?;
    let record = Source {
        home: home.to_owned(),
        native: source.to_owned(),
    };
    let native = native.to_owned();
    run_on_blocking_thread(move || publication::pending(&record, &native))
        .await
        .map_err(io::Error::from)
}

/// Check on the original disk after reading possibly large transcripts.
pub(crate) async fn require_idle(home: &Path, native: &str) -> io::Result<()> {
    if crate::live_sessions::conversation_writer(home, native, None, WriterRead::Current).await?
        != ConversationWriter::Available
    {
        return Err(io::Error::other(
            "Claude Code may still be using this conversation.",
        ));
    }
    Ok(())
}

impl Source {
    /// Apply a host-authorized operation after checking its native location.
    pub(crate) async fn apply(self, data: &Path, operation: Operation) -> io::Result<CopyReply> {
        check_session_id(&self.native)?;
        if !check_local_home(data, &self.home).await? {
            return Err(io::ErrorKind::NotFound.into());
        }
        match operation {
            Operation::Publish {
                claim,
                through,
                title,
            } => {
                let file = find_claude_conversation_file(&self.home, &self.native)
                    .await?
                    .ok_or(io::ErrorKind::NotFound)?;
                publication::publish(self, file, claim, &through, title).await
            }
            operation @ (Operation::Pending | Operation::Settle { .. }) => {
                publication::receipt(self, operation)
                    .await
                    .map(CopyReply::Receipt)
            }
        }
    }
}

#[derive(Clone)]
struct Original {
    sources: ClaudeSpawnSources,
    guest: Option<Arc<GuestHome>>,
    source: Source,
}

impl Original {
    fn new(
        sources: &ClaudeSpawnSources,
        mut guest: Option<Arc<GuestHome>>,
        home: PathBuf,
        native: String,
    ) -> Self {
        if let Some(guest) = &mut guest {
            Arc::make_mut(guest).require_running();
        }
        Self {
            sources: sources.clone(),
            guest,
            source: Source { home, native },
        }
    }
    async fn apply(&self, operation: Operation) -> Result<CopyReply, DriverError> {
        if let Some(guest) = &self.guest {
            return Request::Copy(self.source.clone(), operation)
                .send(&self.sources.spawner, guest)
                .await;
        }
        self.source
            .clone()
            .apply(&self.sources.data_folder, operation)
            .await
            .map_err(internal)
    }
    async fn recover(&self) -> Result<(), DriverError> {
        if let Some(claim) = self.apply(Operation::Pending).await?.receipt()?
            && claim.owner != *OWNER
        {
            self.settle(claim, false).await?;
        }
        Ok(())
    }
    async fn settle(&self, claim: Claim, committed: bool) -> Result<(), DriverError> {
        let home = &self.source.home;
        let id = claim.native.to_string();
        let keep = committed
            || self
                .sources
                .retains_native(home, &id, self.guest.as_deref(), None)
                .await?;
        if !keep {
            self.sources
                .require_unused(home, &id, self.guest.clone())
                .await?;
        }
        if let Some(settled) = self
            .apply(Operation::Settle { claim, keep })
            .await?
            .receipt()?
            && settled != claim
        {
            return Err(internal(io::Error::from(io::ErrorKind::InvalidData)));
        }
        Ok(())
    }
}

impl ClaudeSpawnSources {
    /// Check for another binding or retained claim on this exact home and place.
    pub(crate) async fn retains_native(
        &self,
        home: &Path,
        native: &str,
        guest: Option<&GuestHome>,
        excluding: Option<SessionId>,
    ) -> Result<bool, DriverError> {
        let place = guest
            .map(|guest| Place::Wsl(guest.place.clone()))
            .or_else(sidekicks_workspace::wsl::native_place);
        let home = home.to_owned();
        let native = native.to_owned();
        self.pool
            .read(ReadLength::Short, move |connection| {
                retained_conversation(
                    connection,
                    &DESCRIPTOR.provider_id(),
                    place.as_ref(),
                    &home,
                    &native,
                    excluding,
                )
                .map_err(ProviderAccountRegistryError::from)
            })
            .await
            .map_err(internal)
    }

    /// Accept only a known idle conversation, including any terminal owner.
    pub(crate) async fn require_unused(
        &self,
        home: &Path,
        native: &str,
        guest: Option<Arc<GuestHome>>,
    ) -> Result<(), DriverError> {
        if self
            .writer(home.to_owned(), native, guest, None, WriterRead::Current)
            .await
            .map_err(internal)?
            != ConversationWriter::Available
        {
            return Err(internal(io::Error::other(
                "Claude Code may still be using this conversation.",
            )));
        }
        Ok(())
    }

    /// A prior host may have stopped between publication and the binding transaction.
    /// Never wait for cleanup to resume or scan other sources.
    pub(crate) fn recover_fork(
        &self,
        guest: Option<Arc<GuestHome>>,
        home: PathBuf,
        source: String,
    ) {
        let original = Original::new(self, guest, home, source);
        tokio::spawn(async move {
            if let Err(error) = original.recover().await {
                tracing::warn!(%error,"could not settle an interrupted Claude fork");
            }
        });
    }
}

/// Holds the published copy until the binding transaction commits or is abandoned.
pub(crate) struct PendingCopy {
    original: Option<Original>,
    claim: Claim,
    prompts: CopiedPrompts,
}

impl PendingCopy {
    /// Publish once on the original disk, retaining responsibility for failed adoption.
    pub(crate) async fn publish(
        sources: &ClaudeSpawnSources,
        guest: Option<Arc<GuestHome>>,
        home: PathBuf,
        source: String,
        through: Cut,
        title: String,
    ) -> Result<Self, DriverError> {
        let original = Original::new(sources, guest, home, source);
        original.recover().await?;
        // Shield publication from cancellation. A dropped result settles exactly once.
        tokio::spawn(async move {
            let claim = Claim {
                owner: *OWNER,
                native: mint_uuid_v7(),
            };
            let result = original
                .apply(Operation::Publish {
                    claim,
                    through,
                    title,
                })
                .await;
            // From here even a bad reply or a failed host-side read retires
            // only this claim. No binding can take up an unverified copy.
            let mut pending = Self {
                original: Some(original),
                claim,
                prompts: CopiedPrompts::new(),
            };
            let CopyReply::Published {
                claim: returned,
                digest,
                prompts,
            } = result?
            else {
                return Err(internal(io::Error::from(io::ErrorKind::InvalidData)));
            };
            if returned != claim {
                return Err(internal(io::Error::from(io::ErrorKind::InvalidData)));
            }
            let original = pending
                .original
                .as_ref()
                .expect("the receipt has one owner");
            pending.prompts = if let Some(guest) = &original.guest {
                let home = guest.host_path(&original.source.home);
                publication::guest_prompts(home, &original.source.native, claim, digest)
                    .await
                    .map_err(internal)?
            } else {
                prompts
            };
            Ok(pending)
        })
        .await
        .map_err(internal)?
    }

    /// The fresh native identity recorded in the published transcript.
    pub(crate) fn native(&self) -> String {
        self.claim.native.to_string()
    }

    /// Move only the verified prompt mapping into the binding write.
    pub(crate) fn take_prompts(&mut self) -> CopiedPrompts {
        std::mem::take(&mut self.prompts)
    }

    /// Settle the claim according to the outcome of recording the new binding.
    pub(crate) async fn finish(mut self, committed: bool) -> Result<(), DriverError> {
        let original = self.original.take().expect("the receipt has one owner");
        let claim = self.claim;
        tokio::spawn(async move { original.settle(claim, committed).await })
            .await
            .map_err(internal)?
    }

    /// Hold the receipt until the existing restart fence reports success or closes.
    pub(crate) fn after_binding(self, mut fence: watch::Receiver<bool>) {
        tokio::spawn(async move {
            let committed = fence.wait_for(|recorded| *recorded).await.is_ok();
            if let Err(error) = self.finish(committed).await {
                tracing::warn!(%error,"could not settle a restarted Claude fork");
            }
        });
    }
}

impl Drop for PendingCopy {
    fn drop(&mut self) {
        if let Some(original) = self.original.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let claim = self.claim;
            runtime.spawn(async move {
                if let Err(error) = original.settle(claim, false).await {
                    tracing::warn!(%error,"could not settle an abandoned Claude fork");
                }
            });
        }
    }
}
