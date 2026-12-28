//! A message as Codex's turn input takes it: its words as a text item, none on a message of files
//! alone, each skill picked for it as a `skill` item naming the file Codex listed it from, and its
//! staged files, a picture as a `localImage` item naming its stored copy and any other file as a
//! text item in its own place naming its stored copy, which the agent opens itself, or saying why
//! it could not be delivered.
//! Codex leaves a `mention` item out of what the model reads, so a file never goes as one.

use sidekicks_contracts::provider::account::record::ProviderAccountId;
use std::error::Error;
use std::sync::Arc;

use sidekicks_contracts::artifacts::id::ArtifactId;
use sidekicks_contracts::run::queue::{MessageText, QueuedSkillPick};
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::text::is_blank;
use sidekicks_provider::driver::attachments::{
    AttachmentResolver, ProviderAttachment, compose_attachment_text, resolve_message_attachments,
};
use sidekicks_provider::driver::run_control::PickedSkill;
use sidekicks_provider::driver::session_pack::SkillPack;

use crate::app_server_protocol::{
    LocalImageUserInputType, SkillUserInputType, TextUserInputType, UserInput,
};
use crate::commands::{picked_skills, read_codex_skill_listing, request_skill_listing};
use crate::service::supervisor::CodexService;
use crate::session::errors::CodexError;
use crate::session::state::{CodexSessionRecord, CodexTurnMessage};
use crate::transport::connection::CodexAppServerConnection;

/// The picture formats Codex is handed as an image rather than as a file to open.
const CODEX_PICTURE_MEDIA_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// One of the person's messages with its staged files bound to their stored copies, in staging
/// order, as a run's opening or a steer carries it. Fails with the resolver's own error when the
/// stored copies could not be read at all.
pub(crate) async fn resolve_codex_turn_message(
    resolver: &dyn AttachmentResolver,
    session_id: &SessionId,
    content: &MessageText,
    attachments: &[ArtifactId],
    skills: &[QueuedSkillPick],
) -> Result<CodexTurnMessage, Box<dyn Error + Send + Sync>> {
    Ok(CodexTurnMessage {
        text: content.as_str().to_owned(),
        skills: skills.to_vec(),
        attachments: resolve_message_attachments(resolver, session_id, attachments).await?,
    })
}

/// The service and project of a turn or registered steer. A steer can wait for earlier
/// input, so its actual payer is selected after that wait.
pub(crate) struct CodexMessageSource {
    /// The service that owns the registered connection.
    pub(crate) service: Arc<CodexService>,
    session_id: SessionId,
    folder: String,
    pack: Arc<SkillPack>,
}

impl CodexMessageSource {
    /// Retain the conversation's project without retaining a login.
    pub(crate) fn of(record: &CodexSessionRecord) -> Self {
        Self {
            service: Arc::clone(&record.service),
            session_id: record.session_id,
            folder: record
                .thread_settings
                .working_directory
                .to_string_lossy()
                .into_owned(),
            pack: Arc::clone(&record.thread_settings.skill_pack),
        }
    }

    /// The caller holds the connection's payer. Read one fresh listing for the whole
    /// unsent input and use only paths from it. Never expand the message's words again.
    pub(crate) async fn compose(
        &self,
        connection: &CodexAppServerConnection,
        account: &ProviderAccountId,
        messages: &[CodexTurnMessage],
    ) -> Result<(Vec<UserInput>, Arc<SkillPack>), CodexError> {
        // An unanswered catalog request precedes input and cannot be an unanswered steer.
        let catalog_failure = |error| {
            if matches!(error, CodexError::Unanswered { .. }) {
                CodexError::Driver(
                    sidekicks_provider::driver::contract::error::DriverError::Internal(Box::new(
                        error,
                    )),
                )
            } else {
                error
            }
        };
        let mut pack = Arc::clone(&self.pack);
        let listing = if messages.iter().any(|message| !message.skills.is_empty()) {
            let (current, reply) = request_skill_listing(
                &self.service,
                self.session_id,
                account,
                connection,
                Some(self.folder.clone()),
                true,
            )
            .await
            .map_err(catalog_failure)?;
            pack = current;
            Some(read_codex_skill_listing(&reply, account.clone(), &pack)?.listing)
        } else {
            None
        };
        let mut input = Vec::new();
        for message in messages {
            let skills = if let Some(listed) = &listing {
                picked_skills(&pack, &listed.skill_files, &message.skills)
                    .map_err(CodexError::Driver)?
            } else {
                Vec::new()
            };
            input.extend(compose_codex_message_input(message, &skills));
        }
        Ok((input, pack))
    }
}

/// Keep each message's original order, with annotations following their images.
pub(crate) fn compose_codex_message_input(
    message: &CodexTurnMessage,
    skills: &[PickedSkill],
) -> Vec<UserInput> {
    (!is_blank(&message.text))
        .then(|| compose_codex_text_input(message.text.clone()))
        .into_iter()
        .chain(skills.iter().map(|skill| UserInput::SkillUserInput {
            name: skill.name.as_str().to_owned(),
            path: skill.path.as_str().to_owned(),
            type_: SkillUserInputType::Skill,
        }))
        .chain(message.attachments.iter().flat_map(|attachment| {
            std::iter::once(compose_attachment_input(attachment)).chain(
                attachment
                    .marks_text()
                    .map(|text| compose_codex_text_input(text.to_owned())),
            )
        }))
        .collect()
}

/// One text item carrying `text` as typed, with no marked spans.
pub(crate) fn compose_codex_text_input(text: String) -> UserInput {
    UserInput::TextUserInput {
        text,
        text_elements: Vec::new(),
        type_: TextUserInputType::Text,
    }
}

// A picture Codex reads as an image; any other file, or a file that could not be bound, as the
// line naming it in its own place.
fn compose_attachment_input(attachment: &ProviderAttachment) -> UserInput {
    match attachment {
        ProviderAttachment::Resolved(resolved)
            if CODEX_PICTURE_MEDIA_TYPES.contains(&resolved.media_type.as_str()) =>
        {
            UserInput::LocalImageUserInput {
                detail: None,
                path: resolved.path.to_string_lossy().into_owned(),
                type_: LocalImageUserInputType::LocalImage,
            }
        }
        ProviderAttachment::Resolved(_) | ProviderAttachment::Unresolved(_) => {
            compose_codex_text_input(compose_attachment_text(attachment))
        }
    }
}
