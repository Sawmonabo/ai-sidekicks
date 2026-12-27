//! The staged files a message carries, as a driver hands them to its provider: each bound to the
//! stored copy the provider reads, in the order they were staged, and one the daemon could not bind
//! standing in its own place as an unresolved marker, so no file is ever left out unsaid; and a
//! provider's refusal of a picture too large for it.

use std::error::Error;
use std::path::PathBuf;

use futures::future::BoxFuture;
use sidekicks_contracts::artifacts::attachment_reference::{
    UnresolvedAttachmentCause, UnresolvedAttachmentMarker,
};
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{BoundedText, NonEmptyText, is_blank};

/// A provider's own refusal of a picture too large for it, which staging asks for each file.
#[derive(Clone, Copy, Debug)]
pub struct PictureRefusal {
    /// The provider's own sentence refusing a file of `media_type` whose bytes are `byte_length`
    /// long; `None` where the provider takes it.
    pub refusal: fn(media_type: &str, byte_length: u64) -> Option<String>,
}

/// One staged file bound to its stored copy: the absolute path the provider reads, the file's own
/// name, the media type read from its bytes and its size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAttachment {
    /// The attachment's artifact.
    pub artifact_id: ArtifactId,
    /// The stored copy's absolute path.
    pub path: PathBuf,
    /// The file's own name.
    pub file_name: BoundedText<1, FILE_PATH_MAX_LEN>,
    /// The media type read from the file's bytes.
    pub media_type: NonEmptyText,
    /// Its size in bytes, as measured when it was stored.
    pub size_bytes: SafeInt<0>,
    /// A Preview picture carries its annotations with it on every delivery.
    pub marks: Option<PictureMarks>,
}

/// The annotation part of a marked picture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureMarks {
    /// How many marks the composer and waiting row show.
    pub count: SafeInt<1>,
    /// The page address and width, marks and their elements, as JSON.
    pub text: String,
}

/// One attachment as a driver hands it to its provider, a bound file or the marker in its place.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProviderAttachment {
    /// A file bound to its stored copy.
    Resolved(ResolvedAttachment),
    /// The marker in the place of a file that could not be bound.
    Unresolved(UnresolvedAttachmentMarker),
}

impl ProviderAttachment {
    /// The text block to follow a marked image, only when the image itself resolved.
    pub fn marks_text(&self) -> Option<&str> {
        match self {
            Self::Resolved(file) => file.marks.as_ref().map(|marks| marks.text.as_str()),
            Self::Unresolved(_) => None,
        }
    }
}

/// Why a message's stored copies could not be read at all: the store closed with the daemon's
/// stop, or the read failed.
#[derive(Debug, thiserror::Error)]
pub enum AttachmentReadError {
    /// The store closed with the daemon's stop, so nothing is read any more.
    #[error("the stored files were not read: the store is closed")]
    StoreClosed,
    /// The read of the stored copies failed.
    #[error("the stored files could not be read")]
    Failed(#[source] Box<dyn Error + Send + Sync>),
}

/// Binds a message's attachments to their stored copies, answering one entry per id in the same
/// order; an id it cannot bind, its stored record damaged among them, is an unresolved marker in
/// its place. Fails as [`AttachmentReadError`] says when the stored copies could not be read at
/// all. Wired by the daemon.
pub trait AttachmentResolver: Send + Sync {
    /// The attachments `artifact_ids` of a message in `session_id`, one per id in order.
    fn resolve_attachments(
        &self,
        session_id: SessionId,
        artifact_ids: Vec<ArtifactId>,
    ) -> BoxFuture<'_, Result<Vec<ProviderAttachment>, AttachmentReadError>>;

    /// Reads a bounded inline attachment after the provider has accepted its declared size.
    /// Verify the same session, manifest and stored bytes. Never reopen the provider-facing
    /// path for inline data. A missing or changed copy fails as an attachment read error.
    fn read_inline<'a>(
        &'a self,
        session_id: SessionId,
        file: &'a ResolvedAttachment,
    ) -> BoxFuture<'a, Result<Vec<u8>, AttachmentReadError>>;
}

/// Binds a message's attachments in staging order; one with none asks the resolver nothing. An
/// error is the resolver's own.
pub async fn resolve_message_attachments(
    resolver: &dyn AttachmentResolver,
    session_id: &SessionId,
    artifact_ids: &[ArtifactId],
) -> Result<Vec<ProviderAttachment>, AttachmentReadError> {
    if artifact_ids.is_empty() {
        return Ok(Vec::new());
    }
    resolver
        .resolve_attachments(*session_id, artifact_ids.to_vec())
        .await
}

/// The line an agent reads for a file given to it by its path, which it opens itself, or for one
/// that could not be delivered, naming why.
pub fn compose_attachment_text(attachment: &ProviderAttachment) -> String {
    match attachment {
        ProviderAttachment::Resolved(resolved) => format!(
            "Attached file {}: {}",
            resolved.file_name.as_str(),
            resolved.path.to_string_lossy()
        ),
        ProviderAttachment::Unresolved(marker) => format!(
            "Attached file {} was not delivered: {}.",
            marker.artifact_id,
            reason_of(marker.cause)
        ),
    }
}

/// A message as words alone, for a reader that takes only text: its words, then a line per
/// attachment in staging order; a message of files alone is its lines alone.
pub fn compose_message_text(content: &str, attachments: &[ProviderAttachment]) -> String {
    let mut text = if is_blank(content) {
        String::new()
    } else {
        content.to_owned()
    };
    for attachment in attachments {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&compose_attachment_text(attachment));
        if let Some(marks) = attachment.marks_text() {
            text.push('\n');
            text.push_str(marks);
        }
    }
    text
}

// What the agent reads in the place of a file that could not be delivered for `cause`.
const fn reason_of(cause: UnresolvedAttachmentCause) -> &'static str {
    match cause {
        UnresolvedAttachmentCause::Deleted => "it was deleted",
        UnresolvedAttachmentCause::Unreadable => "its stored record could not be read",
    }
}
