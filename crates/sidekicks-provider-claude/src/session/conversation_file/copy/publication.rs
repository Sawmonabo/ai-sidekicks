//! Hold the original project through exclusive publication. One private receipt
//! per source survives a lost reply, cancellation or a stop before rebind.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, Write};
use std::ops::ControlFlow;
use std::path::PathBuf;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use serde_json::error::Category;
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_contracts::wire::id::IdError;
use sidekicks_platforms::{
    ConditionalWrite, DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, HeldTemporary,
    file_facts_of, is_regular_write_stage, retain_file_attributes, write_file_atomically_while,
};
use sidekicks_provider::driver::session_control::CopiedPrompts;
use sidekicks_std::file::run_on_blocking_thread;
use sidekicks_store::database::stored_column::StoredJsonFault;

use super::super::chain::{ChainLinks, scan};
use super::super::{ConversationEntry, find_claude_conversation_file, read_conversation_lines};
use super::{Claim, CopyReply, Cut, Operation, Source, rewrite};

const MAX_RECEIPT_BYTES: u64 = 128 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    claim: Claim,
    home: PathBuf,
    root: DirectoryIdentity,
    project: PathBuf,
    directory: DirectoryIdentity,
    source: String,
    original: FileFacts,
    copy: EntryIdentity,
    created: SystemTime,
    proof: Proof,
    temporary: PathBuf,
    stage: Option<DirectoryIdentity>,
}

// The initial claim authorizes only the locked private stage. No final name
// belongs to this operation until its digest has been durably recorded.
#[derive(Serialize, Deserialize)]
enum Proof {
    Pending,
    Complete([u8; 32]),
}

#[derive(Debug, thiserror::Error)]
#[error("The original Claude Code conversation or its copy changed.")]
struct CopyChanged(#[source] Option<IdError>);

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, CopyChanged(None))
}

// The parser can quote private receipt fields. Preserve the original read
// failure or JSON error kind, exposing only the parse category and location.
fn receipt_read_error(error: serde_json::Error) -> io::Error {
    let kind = match error.classify() {
        Category::Io => return error.into(),
        Category::Syntax | Category::Data => io::ErrorKind::InvalidData,
        Category::Eof => io::ErrorKind::UnexpectedEof,
    };
    io::Error::new(kind, StoredJsonFault::from(error))
}

fn check(ok: bool) -> io::Result<()> {
    if ok { Ok(()) } else { Err(invalid()) }
}

fn name(native: &str) -> PathBuf {
    PathBuf::from(format!("{native}.jsonl"))
}

fn marker(source: &Source) -> PathBuf {
    PathBuf::from(format!(".sidekicks-fork-{}", source.native))
}

fn digest(mut file: &File) -> io::Result<blake3::Hash> {
    file.rewind()?;
    let size = file.metadata()?.len();
    let mut hasher = blake3::Hasher::new();
    check(io::copy(&mut file.take(size.saturating_add(1)), &mut hasher)? == size)?;
    Ok(hasher.finalize())
}

// Check the digest of the bytes actually written against the held file.
struct Staging<'a> {
    file: &'a File,
    hash: blake3::Hasher,
}

impl Write for Staging<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

pub(super) async fn publish(
    source: Source,
    file: PathBuf,
    claim: Claim,
    through: &Cut,
    title: String,
) -> io::Result<CopyReply> {
    let directory = file.parent().ok_or_else(invalid)?.to_owned();
    let home = source.home.clone();
    let selected = directory.clone();
    let native = name(&source.native);
    let (root, parent, input, original) = run_on_blocking_thread(move || {
        let root = HeldFolder::open(&home)?;
        let parent = HeldFolder::open_stored(&home, &selected)?;
        let (input, original) = parent
            .open_isolated_file(&selected, &native)?
            .ok_or(io::ErrorKind::NotFound)?;
        Ok((root, parent, input, original))
    })
    .await
    .map_err(io::Error::from)?;
    let mut links = ChainLinks::default();
    let mut previous_title = None;
    let mut valid = true;
    let opened = tokio::fs::File::from_std(input.try_clone()?);
    let end = read_conversation_lines::<ConversationEntry>(opened, &file, 0, |line| {
        let mut entry = line.entry;
        if !line.is_terminated
            || entry
                .session_id
                .as_ref()
                .is_some_and(|id| id != &source.native)
        {
            valid = false;
            return ControlFlow::Break(());
        }
        if let Some(value) = entry.take_title() {
            previous_title = Some(value);
        }
        links.record(entry, line.text);
        ControlFlow::Continue(())
    })
    .await?;
    let chain = match through {
        Cut::Entry(id) => links.through(Some(id))?,
        Cut::Turn(id) => links.through_turn(id)?,
    };
    check(valid && end == original.size && chain.bytes == original.size)?;
    let title = if title.trim().is_empty() {
        format!(
            "{} (fork)",
            previous_title
                .filter(|s| !s.is_empty())
                .as_deref()
                .unwrap_or("Forked session")
        )
    } else {
        title
    };
    let (published, facts, receipt) = run_on_blocking_thread(move || {
        let native = claim.native.to_string();
        let target = name(&native);
        check(parent.open_isolated_file(&directory, &target)?.is_none())?;
        let root_id = DirectoryIdentity::read(&source.home)?;
        let directory_id = DirectoryIdentity::read(&directory)?;
        root.require_identity(&source.home, root_id)?;
        parent.require_identity(&directory, directory_id)?;
        let mut copy = HeldTemporary::create_copy(&parent, &directory, None)?;
        let (entry, stage) = copy.copy_entry()?;
        let temporary = PathBuf::from(entry.file_name().ok_or_else(invalid)?);
        let output = copy.file();
        let mut receipt = Receipt {
            claim,
            home: source.home.clone(),
            root: root_id,
            project: directory.clone(),
            directory: directory_id,
            source: source.native.clone(),
            original,
            copy: file_facts_of(output)?.identity,
            created: output.metadata()?.created()?,
            proof: Proof::Pending,
            temporary,
            stage,
        };
        let pending = receipt.save(&source, &root, &parent, None)?;
        let output = copy.begin_copy()?;
        let mut writer = Staging {
            file: output,
            hash: blake3::Hasher::new(),
        };
        rewrite::write(&input, &mut writer, &chain, &source.native, &native, &title)?;
        output.sync_all()?;
        receipt.proof = Proof::Complete(*writer.hash.finalize().as_bytes());
        let held = retain_file_attributes(output)?;
        let ready = file_facts_of(&held)?;
        receipt.check_bytes(output, ready)?;
        let saved = receipt.save(&source, &root, &parent, Some(&pending))?;
        copy.publish_copy_while(&parent, &target, || {
            saved.current()?;
            parent.require_identity(&directory, receipt.directory)?;
            let (_, current) = parent
                .open_isolated_file(&directory, &name(&source.native))?
                .ok_or_else(invalid)?;
            check(
                current == original
                    && digest(&input)? == chain.hash
                    && file_facts_of(&input)? == original
                    && file_facts_of(&held)? == ready,
            )
        })?;
        parent.flush(&directory)?;
        let (published, facts) = parent
            .open_isolated_file(&directory, &target)?
            .ok_or_else(invalid)?;
        // The prompt scan below checks the digest as it reads this handle.
        receipt.check_identity(&published, facts)?;
        Ok((published, facts, receipt))
    })
    .await
    .map_err(io::Error::from)?;
    let digest = receipt.digest()?;
    let prompts = published_prompts(published, facts, &receipt.source, claim, digest).await?;
    Ok(CopyReply::Published {
        claim,
        digest,
        prompts,
    })
}

// The guest supplies no host path. Locate the fresh host-minted id under
// the selected profile and read only the file opened under its held parent.
pub(super) async fn guest_prompts(
    home: PathBuf,
    source: &str,
    claim: Claim,
    digest: [u8; 32],
) -> io::Result<CopiedPrompts> {
    let native = claim.native.to_string();
    let path = find_claude_conversation_file(&home, &native)
        .await?
        .ok_or_else(invalid)?;
    let (file, facts) = run_on_blocking_thread(move || {
        let project = path.parent().ok_or_else(invalid)?;
        let parent = HeldFolder::open_stored(&home, project)?;
        parent
            .open_isolated_file(project, &name(&native))?
            .ok_or_else(invalid)
    })
    .await
    .map_err(io::Error::from)?;
    published_prompts(file, facts, source, claim, digest).await
}

// Fold aliases into the final digest pass. Only a retained person's prompt
// gets a fresh physical submit id. Merged members and attachment entry ids
// are not separate submitted prompts.
async fn published_prompts(
    file: File,
    facts: FileFacts,
    source: &str,
    claim: Claim,
    digest: [u8; 32],
) -> io::Result<CopiedPrompts> {
    let native = claim.native.to_string();
    let mut prompts = CopiedPrompts::new();
    let mut input = tokio::fs::File::from_std(file);
    let hash = scan(
        &mut input,
        &name(&native),
        facts.size,
        |entry, _| {
            check(entry.session_id.as_deref() == Some(native.as_str()))?;
            if entry.is_person_prompt() {
                let fork = entry.forked_from.as_ref().ok_or_else(invalid)?;
                check(fork.session_id.as_deref() == Some(source))?;
                let original = fork.message_uuid.as_deref().ok_or_else(invalid)?;
                let copied = entry.uuid.as_deref().ok_or_else(invalid)?;
                // Terminal prompts may not have a queue-compatible id.
                if let Ok(id) = QueueItemId::new(original) {
                    let new_id = QueueItemId::new(copied).map_err(|error| {
                        io::Error::new(io::ErrorKind::InvalidData, CopyChanged(Some(error)))
                    })?;
                    check(new_id != id && prompts.insert(id, new_id).is_none())?;
                }
            }
            Ok(())
        },
        std::convert::identity,
    )
    .await?;
    check(hash.as_bytes() == &digest)?;
    let file = input.into_std().await;
    run_on_blocking_thread(move || check(file_facts_of(&file)? == facts))
        .await
        .map_err(io::Error::from)?;
    Ok(prompts)
}

impl Receipt {
    fn check_generations(&self) -> io::Result<()> {
        check(
            !self.root.is_ambiguous()
                && !self.directory.is_ambiguous()
                && !self.stage.is_some_and(DirectoryIdentity::is_ambiguous),
        )
    }

    fn save(
        &self,
        source: &Source,
        root: &HeldFolder,
        parent: &HeldFolder,
        previous: Option<&Settlement>,
    ) -> io::Result<Settlement> {
        // A pending claim must be recoverable before the empty copy gives up cleanup.
        self.check_generations()?;
        let bytes = serde_json::to_vec(self)?;
        check(bytes.len() as u64 <= MAX_RECEIPT_BYTES)?;
        let identity = write_file_atomically_while(
            &self.home.join(marker(source)),
            &bytes,
            root,
            ConditionalWrite::Private(previous.map(|saved| &saved.file)),
            || {
                root.require_identity(&self.home, self.root)?;
                parent.require_identity(&self.project, self.directory)?;
                if let Some(saved) = previous {
                    saved.current()?;
                }
                Ok(true)
            },
            |_| true,
        )
        .map_err(io::Error::other)?
        .ok_or(io::ErrorKind::AlreadyExists)?;
        root.flush(&self.home)?;
        let saved = select(source, &Operation::Pending)?.ok_or_else(invalid)?;
        check(saved.facts.identity == identity && saved.bytes == bytes)?;
        Ok(saved)
    }

    fn digest(&self) -> io::Result<[u8; 32]> {
        match self.proof {
            Proof::Pending => Err(invalid()),
            Proof::Complete(digest) => Ok(digest),
        }
    }

    fn check_identity(&self, file: &File, facts: FileFacts) -> io::Result<()> {
        check(
            facts.identity == self.copy
                && facts.link_count == 1
                && self.created == file.metadata()?.created()?,
        )
    }

    fn check_bytes(&self, file: &File, facts: FileFacts) -> io::Result<()> {
        self.check_identity(file, facts)?;
        check(self.digest()? == *digest(file)?.as_bytes() && file_facts_of(file)? == facts)
    }

    // A content or generation change is not permission to discard user work.
    fn select(&self, marker: &Settlement) -> io::Result<Option<(HeldFolder, File, FileFacts)>> {
        self.check_generations()?;
        let project = &self.project;
        let parent = HeldFolder::open_stored(&self.home, project)?;
        parent.require_identity(project, self.directory)?;
        let (_, original) = parent
            .open_isolated_file(project, &name(&self.source))?
            .ok_or_else(invalid)?;
        check(original.identity == self.original.identity)?;
        let target = name(&self.claim.native.to_string());
        if let Some((file, facts)) = parent.open_isolated_file(project, &target)? {
            self.check_bytes(&file, facts)?;
            return Ok(Some((parent, file, facts)));
        }
        // Pre-publication failure, or an interrupted cleanup. A missing copy
        // never permits deleting an unverified staging payload.
        self.retire_stage(marker, &parent)?;
        Ok(None)
    }

    fn retire_stage(&self, marker: &Settlement, parent: &HeldFolder) -> io::Result<()> {
        let project = &self.project;
        marker.current()?;
        check(self.temporary.to_str().is_some_and(is_regular_write_stage))?;
        parent.require_identity(project, self.directory)?;
        match parent.retire_copy_while(project, &self.temporary, self.stage, |file, facts| {
            marker.current()?;
            parent.require_identity(project, self.directory)?;
            match self.proof {
                Proof::Complete(_) => self.check_bytes(file, facts),
                Proof::Pending => {
                    // Directory stages are private and generation-checked by the platform.
                    // A standalone stage must have private access on the file itself.
                    if self.stage.is_none() {
                        parent.verify_record_target(project, &self.temporary, Some(file))?;
                    }
                    self.check_identity(file, facts)
                }
            }
        }) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                parent.require_identity(project, self.directory)?;
                match std::fs::symlink_metadata(project.join(&self.temporary)) {
                    Err(missing) if missing.kind() == io::ErrorKind::NotFound => Ok(()),
                    _ => Err(error),
                }
            }
            result => result,
        }
    }
}

struct Settlement {
    root: HeldFolder,
    record: PathBuf,
    file: File,
    facts: FileFacts,
    bytes: Vec<u8>,
    saved: Receipt,
    copy: Option<(HeldFolder, File, FileFacts)>,
}
impl Settlement {
    fn current(&self) -> io::Result<()> {
        let saved = &self.saved;
        let home = &saved.home;
        self.root.require_identity(home, saved.root)?;
        self.root
            .verify_record_target(home, &self.record, Some(&self.file))?;
        check(
            file_facts_of(&self.file)? == self.facts
                && digest(&self.file)? == blake3::hash(&self.bytes),
        )
    }

    fn finish(self) -> io::Result<()> {
        let saved = &self.saved;
        let home = &saved.home;
        self.current()?;
        if let Some((parent, file, facts)) = &self.copy {
            let directory = &saved.project;
            let target = name(&saved.claim.native.to_string());
            let deleted = parent.remove_regular_file_while(directory, &target, file, || {
                // A shared mapping can change bytes without advancing either
                // timestamp during the writer lookup or the blocking-pool wait.
                saved.check_bytes(file, *facts)?;
                self.current()?;
                parent.require_identity(directory, saved.directory)?;
                Ok(file_facts_of(file)? == *facts)
            })?;
            check(deleted)?;
            parent.flush(directory)?;
        }
        let removed =
            self.root
                .remove_regular_file_while(home, &self.record, &self.file, || {
                    self.current()?;
                    Ok(true)
                })?;
        check(removed)?;
        self.root.flush(home)
    }
}

pub(super) async fn receipt(source: Source, operation: Operation) -> io::Result<Option<Claim>> {
    let settle = matches!(operation, Operation::Settle { .. });
    let Some(settlement) = run_on_blocking_thread(move || select(&source, &operation))
        .await
        .map_err(io::Error::from)?
    else {
        return Ok(None);
    };
    let claim = settlement.saved.claim;
    if settle {
        if settlement.copy.is_some() {
            super::require_idle(&settlement.saved.home, &claim.native.to_string()).await?;
        }
        run_on_blocking_thread(move || settlement.finish())
            .await
            .map_err(io::Error::from)?;
    }
    Ok(Some(claim))
}

fn select(source: &Source, operation: &Operation) -> io::Result<Option<Settlement>> {
    let root = HeldFolder::open(&source.home)?;
    let record = marker(source);
    let Some((mut file, facts)) = root.open_isolated_file(&source.home, &record)? else {
        return Ok(None);
    };
    root.verify_record_target(&source.home, &record, Some(&file))?;
    check(facts.size <= MAX_RECEIPT_BYTES)?;
    let mut bytes = Vec::new();
    (&mut file).take(facts.size + 1).read_to_end(&mut bytes)?;
    let saved: Receipt = serde_json::from_slice(&bytes).map_err(receipt_read_error)?;
    check(
        saved.source == source.native
            && saved.home.as_os_str() == source.home.as_os_str()
            && saved.project.parent() == Some(source.home.join("projects").as_path())
            && saved.claim.native.to_string() != source.native
            && file_facts_of(&file)? == facts,
    )?;
    root.require_identity(&source.home, saved.root)?;
    let mut settlement = Settlement {
        saved,
        root,
        record,
        file,
        facts,
        bytes,
        copy: None,
    };
    if let Operation::Settle { claim, keep } = operation {
        if settlement.saved.claim != *claim {
            return Ok(None);
        }
        if *keep {
            settlement.saved.digest()?;
        } else {
            settlement.copy = settlement.saved.select(&settlement)?;
        }
    }
    Ok(Some(settlement))
}

// A guest file can be listed through a host spelling. Only publication and
// retirement need the native directory generation, and both run on its disk.
pub(super) fn pending(source: &Source, native: &str) -> io::Result<bool> {
    let root = HeldFolder::open(&source.home)?;
    let Some((file, facts)) = root.open_isolated_file(&source.home, &marker(source))? else {
        return Ok(false);
    };
    check(facts.size <= MAX_RECEIPT_BYTES)?;
    let saved: Receipt =
        serde_json::from_reader(file.take(facts.size + 1)).map_err(receipt_read_error)?;
    check(saved.source == source.native)?;
    Ok(saved.claim.native.to_string() == native)
}
