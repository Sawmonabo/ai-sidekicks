//! Reconcile the transferred descriptions with the original publications and the
//! same byte and picture checks used when accepting an attachment locally.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Seek as _};

use file_format::FileFormat;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use sidekicks_contracts::artifacts::manifest::{ArtifactType, Extensible};
use sidekicks_contracts::artifacts::operations::ArtifactPictureSize;
use sidekicks_contracts::free_form_string::FILE_PATH_MAX_LEN;
use sidekicks_contracts::preview::marks::{PreviewMark, PreviewRect};
use sidekicks_contracts::preview::page::PreviewAddress;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::wire::text::BoundedText;
use sidekicks_contracts::workflow::run::step::record::WorkflowStepKey;
use sidekicks_session::create::transfer::{AttachmentSelection, ChatVersions, TransferError};
use sidekicks_std::utf8_stream::Utf8Check;
use tokio_util::sync::CancellationToken;

use super::{Attachment, ChatEntry, ContentHash, changed, check_cancel, hash};
use crate::chat_file_versions::FOLDER_MEDIA_TYPE;
use crate::detection::detect_media_type;
use crate::manifest_write::MEDIA_TYPE_MEMBER;
use crate::picture_size::{inspect_picture, read_generated_png};
use crate::plans::service::PLAN_MEDIA_TYPE;
use crate::publish::produced_media_type;
use crate::validation::{
    FILE_NAME_MEMBER, MARKS_MEMBER, keep_leading_bytes, media_type_of, normalize_file_name,
};

/// Automatic posts name the saved original. Explicit posts and subsequent transfers
/// already have an independent reference without the step's ownership metadata.
pub(super) fn detach_output(
    row: &mut Attachment,
    selected: &AttachmentSelection,
) -> Result<(), TransferError> {
    let manifest = &mut row.manifest;
    if let Some((run, _)) = selected.posted.get(&manifest.id)
        && let Some(output) = manifest.metadata.as_map().get("workflowOutput")
    {
        let step: WorkflowStepKey = serde_json::from_value(output.0.clone())?;
        let mut fields = manifest.metadata.clone().into_map();
        if step.workflow_run_id != *run
            || fields
                .remove("saved")
                .is_none_or(|value| value.0 != Value::Bool(true))
        {
            return Err(changed());
        }
        fields.remove("workflowOutput");
        manifest.metadata = JsonRecord::new(fields).expect("removing fields keeps a valid record");
    }
    Ok(())
}

pub(super) fn inventory(
    rows: &[Attachment],
    session: SessionId,
    selected: &AttachmentSelection,
    mount: Option<RepoMountId>,
    cancel: &CancellationToken,
) -> Result<Option<ChatVersions>, TransferError> {
    let mut originals = HashMap::new();
    let mut previews = HashSet::new();
    let mut seen = HashSet::new();
    let mut positions = HashMap::new();
    let mut digest = Sha256::new();
    digest.update(serde_json::to_vec(&(session, mount))?);
    for item in rows {
        check_cancel(cancel)?;
        let manifest = &item.manifest;
        let id = manifest.id;
        let Extensible::Known(kind) = manifest.artifact_type else {
            return Err(changed());
        };
        let referenced = selected.required.contains(&id) || selected.published.contains(&id);
        if !seen.insert(id)
            || (referenced && manifest.session_id != session)
            || (item.workspace_path.is_none() && item.version != 1)
            || !manifest.rest.is_empty()
        {
            return Err(changed());
        }
        metadata(item, kind, selected)?;
        let version = if let Some((parent, count)) = item.preview_of {
            let original: &Attachment = *originals.get(&parent).ok_or_else(changed)?;
            if count == 0
                || !previews.insert(parent)
                || referenced
                || manifest.session_id != original.manifest.session_id
                || kind != ArtifactType::Design
                || original.media_type != FileFormat::PortableDocumentFormat.media_type()
                || item.media_type != FileFormat::PortableNetworkGraphics.media_type()
                || item.size.is_none()
                || manifest.run_id.is_some()
                || manifest.created_by.is_some()
                || manifest.created_at != original.manifest.created_at
                || manifest.metadata.as_map().len() != 1
            {
                return Err(changed());
            }
            original.workspace_path.is_some()
        } else {
            if let Some(path) = &item.workspace_path {
                let path = match path {
                    ChatEntry::Relative(path) => Some(path.as_str()),
                    ChatEntry::Root => None,
                };
                let number = positions.entry(path).or_insert(0_i64);
                *number += 1;
                if mount.is_none() || *number != item.version {
                    return Err(changed());
                }
            } else if !referenced {
                return Err(changed());
            }
            originals.insert(id, item);
            item.workspace_path.is_some()
        };
        if version {
            // Include only this mount's versions and their generated pages.
            // The source can reproduce this receipt without replaying a sibling log.
            digest.update(serde_json::to_vec(item)?);
        }
    }
    if !selected
        .required
        .iter()
        .all(|id| originals.contains_key(id))
    {
        return Err(changed());
    }
    Ok(mount.map(|mount| ChatVersions {
        mount,
        digest: digest.finalize().into(),
    }))
}

fn metadata(
    row: &Attachment,
    kind: ArtifactType,
    selected: &AttachmentSelection,
) -> Result<(), TransferError> {
    let manifest = &row.manifest;
    let fields = manifest.metadata.as_map();
    let text = |key: &str| fields.get(key).and_then(|value| value.0.as_str());
    if text(MEDIA_TYPE_MEMBER) != Some(row.media_type.as_str()) || row.media_type.is_empty() {
        return Err(changed());
    }
    let file_name = text(FILE_NAME_MEMBER);
    let daemon = manifest.created_by.is_none();
    if let Some((_, posted)) = selected.posted.get(&manifest.id) {
        if !daemon
            || kind != ArtifactType::WorkflowOutput
            || manifest.run_id.is_some()
            || row.plan.is_some()
            || selected.published.contains(&manifest.id)
            || fields.len() != 2
            || file_name != Some(posted.file_name.as_str())
            || row.media_type != posted.mime_type.as_str()
            || manifest.size != posted.size
        {
            return Err(changed());
        }
    } else if kind == ArtifactType::WorkflowOutput
        && (daemon || !selected.published.contains(&manifest.id))
    {
        return Err(changed());
    }
    if daemon
        && ["workflowRunId", "workflowStep", "workflowOutput", "saved"]
            .iter()
            .any(|key| fields.contains_key(*key))
    {
        return Err(changed());
    }
    let marks = if daemon
        && manifest.run_id.is_none()
        && let Some(value) = fields.get(MARKS_MEMBER)
    {
        if kind != ArtifactType::File || row.size.is_none() || row.workspace_path.is_some() {
            return Err(changed());
        }
        Some(mark_count(&value.0)?)
    } else {
        None
    };
    if kind == ArtifactType::File && file_name.is_none()
        || file_name.is_some_and(|name| {
            if marks.is_some() {
                BoundedText::<1, FILE_PATH_MAX_LEN>::new(name.to_owned()).is_none()
                    || name.chars().any(char::is_control)
            } else {
                normalize_file_name(name).as_str() != name
            }
        })
    {
        return Err(changed());
    }
    if let Some(sent) = selected.sent.get(&manifest.id)
        && (sent.mime_type.as_str() != row.media_type
            || sent.size_bytes != manifest.size
            || sent.mark_count != marks
            || file_name.is_some_and(|name| sent.file_name.as_str() != name))
    {
        return Err(changed());
    }
    if let Some(path) = &row.workspace_path {
        if kind != ArtifactType::File || !daemon || manifest.run_id.is_some() || fields.len() != 2 {
            return Err(changed());
        }
        if let ChatEntry::Relative(path) = path {
            sidekicks_workspace::git::transfer::relative(path)?;
            if file_name != Some(normalize_file_name(path.as_str()).as_str()) {
                return Err(changed());
            }
        } else if row.media_type != FOLDER_MEDIA_TYPE {
            return Err(changed());
        }
    }
    if let Some((plan, run, digest)) = selected.plans.get(&manifest.id) {
        if row.plan != Some(*plan)
            || !daemon
            || manifest.run_id != Some(*run)
            || kind != ArtifactType::Summary
            || hash(row)? != ContentHash::of_sha256(digest)
        {
            return Err(changed());
        }
    } else if let Some((plan, source)) = selected.seeds.get(&manifest.id) {
        // A crossing can change the delivered prompt. The immutable seed is
        // the original Markdown identified by the sent message's provenance.
        if row.plan != Some(*plan)
            || !daemon
            || manifest.run_id.is_some()
            || kind != ArtifactType::Summary
            || !selected.published.contains(&manifest.id)
            || *source == manifest.session_id
            || fields.len() != 2
            || text("sourceSessionId") != Some(source.text().as_str())
        {
            return Err(changed());
        }
    } else if row.plan.is_some() {
        return Err(changed());
    }
    Ok(())
}

// Only the browser's resolved marks can accompany a frozen picture. Decode the
// mark after checking the optional hit target attached by the browser.
fn mark_count(value: &Value) -> Result<SafeInt<1>, TransferError> {
    let fields = value
        .as_object()
        .filter(|fields| fields.len() == 3)
        .ok_or_else(changed)?;
    let _: PreviewAddress =
        serde_json::from_value(fields.get("address").ok_or_else(changed)?.clone())?;
    let _: SafeInt<1> = serde_json::from_value(fields.get("width").ok_or_else(changed)?.clone())?;
    let marks = fields
        .get("marks")
        .and_then(Value::as_array)
        .ok_or_else(changed)?;
    for value in marks {
        let mut mark = value.as_object().ok_or_else(changed)?.clone();
        match (mark.remove("elementRef"), mark.remove("box")) {
            (Some(Value::String(_)), Some(bounds)) => {
                let _: PreviewRect = serde_json::from_value(bounds)?;
            }
            (None, None) => {}
            _ => return Err(changed()),
        }
        let _: PreviewMark = serde_json::from_value(Value::Object(mark))?;
    }
    SafeInt::new(marks.len() as u64).ok_or_else(changed)
}

#[derive(Default)]
struct Inspection {
    prefix: Vec<u8>,
    text: Utf8Check,
}

impl io::Write for Inspection {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        keep_leading_bytes(&mut self.prefix, chunk);
        self.text.feed(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Measured once per digest. Distinct names may legitimately declare different
/// text types, or describe the same empty bytes as a file and a folder.
pub(super) struct Payload {
    size: u64,
    format: Option<FileFormat>,
    text: bool,
    dimensions: Option<ArtifactPictureSize>,
}

impl Payload {
    pub(super) fn inspect(
        input: File,
        hash: &ContentHash,
        size: u64,
        preview: bool,
        cancel: &CancellationToken,
    ) -> Result<(File, Self), TransferError> {
        let mut scan = Inspection::default();
        let (mut input, digest) =
            ContentHash::scan(input, size, &mut scan, || cancel.is_cancelled())?;
        hash.require_digest(&digest)?;
        let format = detect_media_type(&scan.prefix);
        let dimensions = inspect_picture(&input)?;
        input.rewind()?;
        check_cancel(cancel)?;
        if preview {
            if format != Some(FileFormat::PortableNetworkGraphics)
                || dimensions.is_none()
                || read_generated_png(input.try_clone()?)? != dimensions
            {
                return Err(changed());
            }
            input.rewind()?;
        }
        check_cancel(cancel)?;
        Ok((
            input,
            Self {
                size,
                format,
                text: scan.text.is_utf8(),
                dimensions,
            },
        ))
    }

    pub(super) fn check(&self, row: &Attachment) -> Result<(), TransferError> {
        if row.manifest.size.get() != self.size {
            return Err(changed());
        }
        let media = row.media_type.as_str();
        // The workflow publisher retains its own media type and does not attach
        // dimensions, even for pictures. Generated PDF pages use the normal checks.
        if row.manifest.artifact_type == Extensible::Known(ArtifactType::WorkflowOutput)
            && row.manifest.created_by.is_none()
        {
            return if row.size.is_none()
                && (!media.ends_with("charset=utf-8") || self.text)
                && produced_media_type(self.format, media.to_owned()) == media
            {
                Ok(())
            } else {
                Err(changed())
            };
        }
        if row.size != self.dimensions {
            return Err(changed());
        }
        let valid = if media == FOLDER_MEDIA_TYPE {
            self.size == 0
                && row.manifest.artifact_type == Extensible::Known(ArtifactType::File)
                && row.manifest.created_by.is_none()
                && row.manifest.run_id.is_none()
        } else if row.plan.is_some() && self.format != Some(FileFormat::PortableDocumentFormat) {
            self.text && media == PLAN_MEDIA_TYPE
        } else {
            media_type_of(self.format, self.text, Some(media)) == media
        };
        if !valid {
            return Err(changed());
        }
        Ok(())
    }
}
