//! Metadata and on-demand text. Large files stay on disk except for one chunk and
//! the part a caller can display.

use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use sidekicks_contracts::agent::definition::{
    AgentDefinitionOrigin, AgentDefinitionScope, ProviderLoadErrors,
};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::jsonrpc::byte_length::json_utf8_byte_length;
use sidekicks_contracts::jsonrpc::framing::MAX_MESSAGE_BYTES;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_TOOL_NAME_MAX_LEN;
use sidekicks_contracts::skill::{
    SkillCallForms, SkillFile, SkillFileReadRequest, SkillFileReadResponse, SkillListEntry,
    SkillPathRefusedReason,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::{FreeFormText, NonEmptyText};
use sidekicks_ipc::registry::HandlerError;
use sidekicks_platforms::{RegularFileOpen, entry_identity, open_regular_file, real_path};
use sidekicks_provider::driver::ProviderDescriptor;
use sidekicks_std::yaml::{YAML_INPUT_BYTES, split_front_matter, split_trimmed_front_matter};
use walkdir::WalkDir;

use super::SkillLibrary;
use super::call_form::plugin_for;
use super::record::Record;
use super::refusal::{internal, not_utf8, path_refused, unreadable};
use crate::definition::file::load_failure;
use crate::wsl::{self, Descriptors, Work};

/// Every skill is a folder containing this file.
pub(super) const ENTRY: &str = "SKILL.md";
/// Maximum bytes passed to the text scanner at a time, before a split UTF-8 character.
pub(super) const CHUNK_BYTES: usize = 1024 * 1024;

/// A row before provider evidence, with enough information to preview its call forms.
pub(super) fn row(
    record: &Record,
    providers: &[&ProviderDescriptor],
) -> Result<SkillListEntry, HandlerError> {
    let name = record
        .folder
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(ENTRY);
    let scope = if record.project.is_some() {
        AgentDefinitionScope::Project
    } else {
        AgentDefinitionScope::Global
    };
    let origin = if record.provider.is_some() {
        AgentDefinitionOrigin::Provider
    } else {
        AgentDefinitionOrigin::Ours
    };
    Ok(SkillListEntry {
        skill_id: record.id,
        name: FreeFormText::new(name.to_owned())
            .or_else(|_| FreeFormText::new(ENTRY.to_owned()))
            .map_err(internal)?,
        description: None,
        folder_revision: NonEmptyText::new(record.id.text().as_str().to_owned())
            .expect("a UUID is nonempty"),
        icon: record.icon.clone(),
        origin,
        origin_provider: record.provider.clone(),
        plugin_name: None,
        scope,
        project_id: record.project,
        folder_path: FilesystemPath::new(record.folder.to_string_lossy().into_owned())
            .map_err(internal)?,
        place: record.place.clone(),
        files: Vec::new(),
        availability: record.availability(providers),
        call_forms: SkillCallForms::new(vec![]).expect("a skill can be off everywhere"),
        orphaned: record.orphaned,
        disabled_in_provider: Vec::new(),
        project_visibility: Vec::new(),
        load_errors: ProviderLoadErrors::new(vec![]).expect("no failures is valid"),
    })
}

/// The editor can list a link but a provider pack must never copy through it.
pub(super) struct Inventory {
    pub(super) files: Vec<SkillFile>,
    pub(super) revision: NonEmptyText,
    copy_error: Option<&'static str>,
}

/// A new revision on any file change, even when the editor wrote the same number of bytes.
pub(super) fn inventory(record: &Record) -> Result<Inventory, HandlerError> {
    const UNREADABLE: &str = "Couldn’t read a file in this skill";
    let mut files = Vec::new();
    let mut copy_error = None;
    let mut hash = blake3::Hasher::new();
    hash.update(record.folder.as_os_str().as_encoded_bytes());
    if let Some(icon) = &record.icon {
        hash.update(icon.as_str().as_bytes());
    }
    for file in WalkDir::new(&record.folder)
        .follow_root_links(false)
        .min_depth(1)
        .sort_by_file_name()
    {
        let file = match file {
            Ok(file) => file,
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn std::error::Error + 'static),
                    "Cannot read an entry in a skill folder"
                );
                copy_error = Some(UNREADABLE);
                continue;
            }
        };
        if file.file_type().is_dir() {
            continue;
        }
        if !file.file_type().is_file() && !file.file_type().is_symlink() {
            copy_error = Some("Can’t copy a special file in this skill");
            continue;
        }
        let relative = file.path().strip_prefix(&record.folder).map_err(internal)?;
        let Some(relative) = relative.to_str() else {
            copy_error = Some("Can’t copy a filename in this skill");
            tracing::warn!(
                path = %file.path().display(),
                "Skipping a non-Unicode filename in a skill"
            );
            continue;
        };
        let path = FilesystemPath::new(relative.replace(std::path::MAIN_SEPARATOR, "/"))
            .map_err(internal)?;
        let identified = entry_identity(file.path()).map_err(internal)?;
        hash.update(identified.identity.to_string().as_bytes());
        let metadata = identified.metadata;
        let readable = match open_regular_file(&record.folder, Path::new(relative)) {
            Ok(RegularFileOpen::Opened(mut file)) => {
                let mut prefix = [0_u8; 8192];
                let read = file.read(&mut prefix);
                if read.is_err() {
                    copy_error = Some(UNREADABLE);
                }
                read.is_ok_and(|count| {
                    let sample = &prefix[..count];
                    !sample.contains(&0)
                        && match std::str::from_utf8(sample) {
                            Ok(_) => true,
                            // A code point can span the end of the sample.
                            Err(error) => {
                                error.error_len().is_none() && metadata.len() > count as u64
                            }
                        }
                })
            }
            Ok(RegularFileOpen::Link) => {
                copy_error = Some("Can’t copy a link in this skill");
                false
            }
            Ok(RegularFileOpen::Gone | RegularFileOpen::SpecialFile) | Err(_) => {
                copy_error = Some(UNREADABLE);
                false
            }
        };
        let size = SafeInt::new(metadata.len()).ok_or_else(unreadable)?;
        hash.update(path.as_str().as_bytes());
        hash.update(&metadata.len().to_le_bytes());
        hash.update(&[u8::from(readable)]);
        if let Ok(stamp) =
            sidekicks_platforms::entry_changed_at(&metadata).or_else(|_| metadata.modified())
        {
            hash.update(
                &stamp
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .to_le_bytes(),
            );
        }
        files.push(SkillFile {
            path,
            size,
            readable,
        });
    }
    files.sort_by(|left, right| {
        (left.path.as_str() != ENTRY)
            .cmp(&(right.path.as_str() != ENTRY))
            .then_with(|| {
                left.path
                    .as_str()
                    .encode_utf16()
                    .cmp(right.path.as_str().encode_utf16())
            })
    });
    Ok(Inventory {
        files,
        revision: NonEmptyText::new(hash.finalize().to_hex().to_string())
            .expect("a hash is nonempty"),
        copy_error,
    })
}

/// Reads a bounded prefix, enough for the YAML document and the beginning of the body.
pub(super) fn read_entry_prefix(file: &mut File) -> Result<String, HandlerError> {
    let mut bytes = Vec::new();
    let limit = YAML_INPUT_BYTES + CHUNK_BYTES;
    file.take(limit as u64)
        .read_to_end(&mut bytes)
        .map_err(|_error| unreadable())?;
    if let Err(error) = std::str::from_utf8(&bytes) {
        if error.error_len().is_some() || bytes.len() != limit {
            return Err(not_utf8());
        }
        bytes.truncate(error.valid_up_to());
    }
    String::from_utf8(bytes).map_err(|_error| not_utf8())
}

/// Byte offset kept out of the body editor. A missing or broken fence belongs to the text.
pub(super) fn body_start(text: &str) -> usize {
    split_front_matter(text)
        .ok()
        .flatten()
        .or_else(|| split_trimmed_front_matter(text).ok().flatten())
        .map_or(0, |entry| text.len() - entry.body.len())
}

/// Read the provider's own name where it loads. Every provider still gets its own failure.
pub(super) fn read_row(
    record: &Record,
    providers: &[&ProviderDescriptor],
    plugin: Option<FreeFormText<PROVIDER_TOOL_NAME_MAX_LEN>>,
) -> Result<SkillListEntry, HandlerError> {
    let mut entry = row(record, providers)?;
    if let Some(name) = plugin {
        entry.origin = AgentDefinitionOrigin::Plugin;
        entry.origin_provider = None;
        entry.plugin_name = Some(name);
    }
    if record.orphaned {
        return Ok(entry);
    }
    let inventory = inventory(record)?;
    entry.files = inventory.files;
    entry.folder_revision = inventory.revision;
    let source =
        checked_file(&record.folder, ENTRY).and_then(|mut file| read_entry_prefix(&mut file));
    let folder_name = entry.name.as_str().to_owned();
    let mut errors = Vec::new();
    let mut preferred = false;
    for descriptor in providers {
        let provider = &descriptor.provider_id();
        let Some(rules) = descriptor.skill_files else {
            continue;
        };
        match source
            .as_ref()
            .map_err(ToString::to_string)
            .and_then(|text| (rules.read)(text, &folder_name))
        {
            Err(reason) => {
                errors.push(load_failure(provider, &reason));
                continue;
            }
            Ok(reading) if !preferred || record.provider.as_ref() == Some(provider) => {
                if let Ok(name) = FreeFormText::new(reading.name) {
                    entry.name = name;
                }
                entry.description = reading.description;
                preferred = true;
            }
            Ok(_) => {}
        }
        if let Some(reason) = inventory.copy_error
            && plugin_for(&entry, provider).is_some()
        {
            errors.push(load_failure(provider, reason));
        }
    }
    entry.load_errors = ProviderLoadErrors::new(errors).expect("one read per provider");
    Ok(entry)
}

/// A listed regular file still inside its original folder. A replaced link must never turn a
/// stale listing into permission to open an unrelated file.
pub(super) fn checked_file(folder: &Path, relative: &str) -> Result<File, HandlerError> {
    if real_path(folder).map_err(|_error| unreadable())? != folder {
        return Err(path_refused(
            relative,
            SkillPathRefusedReason::EscapesFolder,
        ));
    }
    match open_regular_file(folder, Path::new(relative)) {
        Ok(RegularFileOpen::Opened(file)) => Ok(file),
        Ok(RegularFileOpen::Link) => Err(path_refused(
            relative,
            SkillPathRefusedReason::EscapesFolder,
        )),
        Ok(RegularFileOpen::Gone | RegularFileOpen::SpecialFile) | Err(_) => Err(unreadable()),
    }
}

/// Delivers only complete code points, retaining at most the partial character at a boundary.
pub(super) fn read_chunks(
    mut file: File,
    mut consume: impl FnMut(&str),
) -> Result<(), HandlerError> {
    let mut buffer = vec![0; CHUNK_BYTES + 3];
    let mut prefix = 0;
    loop {
        let count = file
            .read(&mut buffer[prefix..])
            .map_err(|_error| unreadable())?;
        if count == 0 {
            return if prefix == 0 { Ok(()) } else { Err(not_utf8()) };
        }
        let end = prefix + count;
        if buffer[..end].contains(&0) {
            return Err(unreadable());
        }
        match std::str::from_utf8(&buffer[..end]) {
            Ok(chunk) => {
                consume(chunk);
                prefix = 0;
            }
            Err(error) if error.error_len().is_none() => {
                let valid = error.valid_up_to();
                consume(std::str::from_utf8(&buffer[..valid]).expect("valid prefix"));
                buffer.copy_within(valid..end, 0);
                prefix = end - valid;
            }
            Err(_) => return Err(not_utf8()),
        }
    }
}

impl SkillLibrary {
    /// Reads the editor's prefix while verifying the entire file is UTF-8.
    pub async fn read_file(
        &self,
        request: SkillFileReadRequest,
    ) -> Result<SkillFileReadResponse, HandlerError> {
        let entry = self.entry(request.skill_id)?;
        let listed = entry
            .files
            .iter()
            .find(|file| file.path == request.path)
            .ok_or_else(|| {
                path_refused(request.path.as_str(), SkillPathRefusedReason::NotListed)
            })?;
        let work = ReadFile {
            readable: listed.readable,
            folder: entry.folder_path,
            request,
        };
        wsl::execute(&self.spawner, entry.place.as_ref(), vec![], work).await
    }
}

/// Reads text by its listed relative path on the disk holding this folder.
#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct ReadFile {
    readable: bool,
    folder: FilesystemPath,
    request: SkillFileReadRequest,
}

impl Work for ReadFile {
    const KIND: wsl::Kind = wsl::Kind::File;
    type Output = SkillFileReadResponse;

    async fn run(self, _: Descriptors) -> Result<Self::Output, HandlerError> {
        let Self {
            folder,
            readable,
            request,
        } = self;
        tokio::task::spawn_blocking(move || {
            let read = if readable {
                read_prefix(Path::new(folder.as_str()), &request)
            } else {
                Err(unreadable())
            };
            read.map_err(|error| {
                let HandlerError::Refused(refusal) = error else {
                    return error;
                };
                if matches!(
                    refusal.code,
                    RefusalCode::SkillNotUtf8 | RefusalCode::SkillFileUnreadable
                ) {
                    HandlerError::Refused(
                        refusal.with_detail(serde_json::json!({"path": request.path})),
                    )
                } else {
                    HandlerError::Refused(refusal)
                }
            })
        })
        .await
        .map_err(internal)?
    }
}

fn read_prefix(
    folder: &Path,
    request: &SkillFileReadRequest,
) -> Result<SkillFileReadResponse, HandlerError> {
    let path = request.path.as_str();
    let mut file = checked_file(folder, path)?;
    if path == ENTRY {
        use std::io::Seek as _;
        let start = body_start(&read_entry_prefix(&mut file)?);
        file.seek(io::SeekFrom::Start(start as u64))
            .map_err(|_error| unreadable())?;
    }
    // Leave room for the response envelope and its size fields even when every character escapes.
    let limit = MAX_MESSAGE_BYTES - 1024;
    let max = usize::try_from(request.max_bytes.get())
        .unwrap_or(usize::MAX)
        .min(limit);
    let mut content = String::new();
    let mut size = 0;
    read_chunks(file, |chunk| {
        if size < max {
            let end = chunk.floor_char_boundary((max - size).min(chunk.len()));
            content.push_str(&chunk[..end]);
        }
        size += chunk.len();
    })?;
    let mut encoded = json_utf8_byte_length(&content).map_err(internal)?;
    while encoded > limit {
        let cut = content.len().saturating_mul(limit) / encoded;
        content.truncate(content.floor_char_boundary(cut));
        encoded = json_utf8_byte_length(&content).map_err(internal)?;
    }
    Ok(SkillFileReadResponse {
        shown_bytes: SafeInt::from_usize(content.len()),
        size: SafeInt::from_usize(size),
        content,
    })
}
