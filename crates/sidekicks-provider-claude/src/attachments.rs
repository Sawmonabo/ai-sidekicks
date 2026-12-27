//! A message's staged files as Claude Code's streaming input takes them: a picture in a format its
//! image block takes as that block, built from the stored bytes, and any other file as its path in
//! the message's words, which the agent opens itself. A picture past Claude Code's size limit is
//! refused before it is read, in Claude Code's own words.

use std::path::PathBuf;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use futures::future::try_join_all;
use serde::Deserialize;
use serde::de::value::StrDeserializer;
use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_provider::driver::attachments::{
    AttachmentReadError, AttachmentResolver, PictureRefusal, ProviderAttachment,
    compose_attachment_text, resolve_message_attachments,
};

use crate::session::transport::user_message::{
    ClaudePictureMediaType, ClaudePictureSource, ClaudeUserContentBlock,
};

/// Claude Code's default per-picture limit on an image block's base64 text, which it checks before
/// a request and Anthropic's API enforces as its 5 MB per-image limit.
pub(crate) const CLAUDE_PICTURE_BASE64_LIMIT: u64 = 5_242_880;

/// Claude Code's picture limit, as the driver answers it to staging.
pub(crate) const CLAUDE_PICTURE_REFUSAL: PictureRefusal = PictureRefusal {
    refusal: refuse_claude_picture,
};

/// Claude Code's own refusal of a file of `media_type` whose bytes are `byte_length` long: `Some`
/// only for a type its image block takes whose base64 text passes
/// [`CLAUDE_PICTURE_BASE64_LIMIT`]. Base64 spends four characters on every three bytes, so the
/// size is known from the file's length. The one check staging and a run's start both make.
pub(crate) fn refuse_claude_picture(media_type: &str, byte_length: u64) -> Option<String> {
    claude_picture_media_type(media_type)?;
    picture_size_refusal(byte_length)
}

fn picture_size_refusal(byte_length: u64) -> Option<String> {
    let base64_size = byte_length.div_ceil(3).saturating_mul(4);
    (base64_size > CLAUDE_PICTURE_BASE64_LIMIT).then(|| {
        format!(
            "Image base64 size ({base64_size}) exceeds API limit \
             ({CLAUDE_PICTURE_BASE64_LIMIT}). Please resize the image before sending."
        )
    })
}

/// Why a message's files could not be composed into Claude Code's blocks.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ClaudeAttachmentError {
    /// The stored copies could not be bound.
    #[error("the message's attachments could not be bound to their stored copies")]
    Unbound(#[source] AttachmentReadError),
    /// A picture is larger than Claude Code takes, in Claude Code's own refusal led by its name.
    #[error("{file_name}: {refusal}")]
    PictureTooLarge {
        /// The picture's own name.
        file_name: String,
        /// Claude Code's own sentence.
        refusal: String,
    },
    /// A picture's stored copy could not be read.
    #[error("the picture's stored copy at {} could not be read", .path.display())]
    PictureUnreadable {
        /// The stored copy.
        path: PathBuf,
        /// The stored copy could not be verified or read.
        #[source]
        failure: AttachmentReadError,
    },
}

/// The attachments in staging order, each marked picture followed by its annotation text.
/// Fails with the resolver's failure, the file system's when a picture cannot be read, and
/// a refusal in Claude Code's own words, naming the file, for a picture past its limit.
pub(crate) async fn compose_claude_attachment_blocks(
    resolver: &dyn AttachmentResolver,
    session_id: &SessionId,
    artifact_ids: &[ArtifactId],
) -> Result<Vec<ClaudeUserContentBlock>, ClaudeAttachmentError> {
    let attachments = resolve_message_attachments(resolver, session_id, artifact_ids)
        .await
        .map_err(ClaudeAttachmentError::Unbound)?;
    let blocks = try_join_all(
        attachments
            .iter()
            .map(|attachment| compose_attachment_block(resolver, *session_id, attachment)),
    )
    .await?;
    Ok(blocks
        .into_iter()
        .zip(&attachments)
        .flat_map(|(block, attachment)| {
            std::iter::once(block).chain(attachment.marks_text().map(|text| {
                ClaudeUserContentBlock::Text {
                    text: text.to_owned(),
                }
            }))
        })
        .collect())
}

impl ClaudeAttachmentError {
    /// Claude Code's own refusal of a picture past its limit, the sentence a run refused at its
    /// start or as it continues carries; `None` for files that could not be bound or read, the
    /// daemon's own failure.
    pub(crate) fn picture_refusal(&self) -> Option<String> {
        matches!(self, Self::PictureTooLarge { .. }).then(|| self.to_string())
    }
}

// One attachment's block: a picture Claude Code's image block takes as that block, anything else
// as its line of words.
async fn compose_attachment_block(
    resolver: &dyn AttachmentResolver,
    session_id: SessionId,
    attachment: &ProviderAttachment,
) -> Result<ClaudeUserContentBlock, ClaudeAttachmentError> {
    let picture = match attachment {
        ProviderAttachment::Resolved(resolved) => {
            claude_picture_media_type(resolved.media_type.as_str())
                .map(|media_type| (resolved, media_type))
        }
        ProviderAttachment::Unresolved(_) => None,
    };
    let Some((resolved, media_type)) = picture else {
        return Ok(ClaudeUserContentBlock::Text {
            text: compose_attachment_text(attachment),
        });
    };
    if let Some(refusal) = picture_size_refusal(resolved.size_bytes.get()) {
        return Err(ClaudeAttachmentError::PictureTooLarge {
            file_name: resolved.file_name.as_str().to_owned(),
            refusal,
        });
    }
    let bytes = resolver
        .read_inline(session_id, resolved)
        .await
        .map_err(|failure| ClaudeAttachmentError::PictureUnreadable {
            path: resolved.path.clone(),
            failure,
        })?;
    Ok(ClaudeUserContentBlock::Image {
        source: ClaudePictureSource::Base64 {
            media_type,
            data: STANDARD.encode(bytes),
        },
    })
}

// The image block's format for a media type read from a file's bytes, by the names the block
// writes, `None` for one it does not take.
fn claude_picture_media_type(media_type: &str) -> Option<ClaudePictureMediaType> {
    ClaudePictureMediaType::deserialize(StrDeserializer::<serde::de::value::Error>::new(media_type))
        .ok()
}

#[cfg(test)]
mod tests {
    use super::{CLAUDE_PICTURE_BASE64_LIMIT, refuse_claude_picture};

    #[test]
    fn claude_codes_picture_check_refuses_past_its_limit_and_only_its_image_types() {
        // The longest file whose base64 text is exactly the limit, at four characters per three
        // bytes; one byte more takes a fourth group.
        let at_limit = CLAUDE_PICTURE_BASE64_LIMIT / 4 * 3;
        assert_eq!(refuse_claude_picture("image/png", at_limit), None);
        assert_eq!(
            refuse_claude_picture("image/png", at_limit + 1).as_deref(),
            Some(
                format!(
                    "Image base64 size ({}) exceeds API limit ({CLAUDE_PICTURE_BASE64_LIMIT}). \
                     Please resize the image before sending.",
                    CLAUDE_PICTURE_BASE64_LIMIT + 4
                )
                .as_str()
            )
        );
        // A picture its image block does not take goes as a path, so no size refuses it.
        assert_eq!(refuse_claude_picture("image/tiff", at_limit * 2), None);
    }
}
