//! Hold the original project through exclusive publication. One private receipt
//! per source survives a lost reply, cancellation or a stop before rebind.

use std::fs::File;
use std::io::{self, Read as _, Seek as _, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::run::queue::QueueItemId;
use sidekicks_platforms::{
    DirectoryIdentity, EntryIdentity, FileFacts, HeldFolder, HeldTemporary, RegularFileChange,
    ReplacementMode, file_facts_of, retain_file_attributes,
};
use sidekicks_provider::driver::session_control::CopiedPrompts;
use sidekicks_std::file::run_on_blocking_thread;

use super::super::chain::{ChainLinks, scan};
use super::super::{ConversationEntry, find_claude_conversation_file, read_conversation_lines};
use super::{Claim, CopyReply, Cut, Operation, Source, rewrite};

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
    created: Option<SystemTime>,
    digest: [u8; 32],
    temporary: PathBuf,
    stage: Option<DirectoryIdentity>,
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "The original Claude Code conversation or its copy changed.",
    )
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

// Keep proof even if a write stops halfway through an entry. Losing power
// before the receipt lands can leave an unpublished private stage, which
// must then be preserved because it no longer has a provable owner.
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
        let record = marker(&source);
        root.verify_record_target(&source.home, &record, None)?;
        check(root.open_isolated_file(&source.home, &record)?.is_none())?;
        let root_id = DirectoryIdentity::read(&source.home)?;
        let directory_id = DirectoryIdentity::read(&directory)?;
        root.require_identity(&source.home, root_id)?;
        parent.require_identity(&directory, directory_id)?;
        let mut copy = HeldTemporary::create_copy(&parent, &directory)?;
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
            created: output.metadata()?.created().ok(),
            digest: [0; 32],
            temporary,
            stage,
        };
        let output = copy.begin_copy()?;
        let mut writer = Staging {
            file: output,
            hash: blake3::Hasher::new(),
        };
        let prepare = (|| {
            rewrite::write(&input, &mut writer, &chain, &source.native, &native, &title)?;
            output.sync_all()?;
            receipt.digest = *writer.hash.finalize().as_bytes();
            let held = retain_file_attributes(output)?;
            let ready = file_facts_of(&held)?;
            receipt.check_bytes(output, ready)?;
            root.require_identity(&source.home, root_id)?;
            parent.require_identity(&directory, directory_id)?;
            let saved = root.write_regular_file_while(
                &source.home,
                &record,
                ReplacementMode::Exact(0o600),
                |file| {
                    serde_json::to_writer(file, &receipt)?;
                    Ok(())
                },
                || Ok(RegularFileChange::Create),
            )?;
            if !saved {
                return Err(io::Error::from(io::ErrorKind::AlreadyExists));
            }
            Ok((held, ready))
        })();
        let (held, ready) = match prepare {
            Ok(proof) => proof,
            Err(error) => {
                receipt.digest = *writer.hash.finalize().as_bytes();
                drop(copy);
                if let Err(why) = receipt.retire_stage(&root, &parent) {
                    tracing::warn!(%why, "could not retire a private Claude fork stage");
                }
                return Err(error);
            }
        };
        root.flush(&source.home)?;
        let saved = select(&source, &Operation::Pending)?.ok_or_else(invalid)?;
        check(saved.bytes == serde_json::to_vec(&receipt)?)?;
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
        receipt.check_identity(&published, facts)?;
        Ok((published, facts, receipt))
    })
    .await
    .map_err(io::Error::from)?;
    let digest = receipt.digest;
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
                    let new_id = QueueItemId::new(copied).map_err(|_| invalid())?;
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
    fn check_identity(&self, file: &File, facts: FileFacts) -> io::Result<()> {
        check(
            facts.identity == self.copy
                && facts.link_count == 1
                && self.created == file.metadata()?.created().ok(),
        )
    }

    fn check_bytes(&self, file: &File, facts: FileFacts) -> io::Result<()> {
        self.check_identity(file, facts)?;
        check(digest(file)?.as_bytes() == &self.digest && file_facts_of(file)? == facts)
    }

    // A content or generation change is not permission to discard user work.
    fn select(&self, root: &HeldFolder) -> io::Result<Option<(HeldFolder, File, FileFacts)>> {
        check(
            !self.root.is_ambiguous() && !self.directory.is_ambiguous() && self.created.is_some(),
        )?;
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
        self.retire_stage(root, &parent)?;
        Ok(None)
    }

    fn retire_stage(&self, root: &HeldFolder, parent: &HeldFolder) -> io::Result<()> {
        check(
            !self.root.is_ambiguous() && !self.directory.is_ambiguous() && self.created.is_some(),
        )?;
        let project = &self.project;
        root.require_identity(&self.home, self.root)?;
        parent.require_identity(project, self.directory)?;
        match parent.retire_copy_while(project, &self.temporary, self.stage, |file, facts| {
            root.require_identity(&self.home, self.root)?;
            parent.require_identity(project, self.directory)?;
            self.check_bytes(file, facts)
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
    check(facts.size <= 128 * 1024)?;
    let mut bytes = Vec::new();
    (&mut file).take(facts.size + 1).read_to_end(&mut bytes)?;
    let saved: Receipt = serde_json::from_slice(&bytes)?;
    check(
        saved.source == source.native
            && saved.home.as_os_str() == source.home.as_os_str()
            && saved.project.parent() == Some(source.home.join("projects").as_path())
            && saved.claim.native.to_string() != source.native
            && file_facts_of(&file)? == facts,
    )?;
    root.require_identity(&source.home, saved.root)?;
    let copy = match operation {
        Operation::Settle { claim, .. } if saved.claim != *claim => return Ok(None),
        Operation::Settle { keep: false, .. } => saved.select(&root)?,
        _ => None,
    };
    Ok(Some(Settlement {
        saved,
        root,
        record,
        file,
        facts,
        bytes,
        copy,
    }))
}

// A guest file can be listed through a host spelling. Only publication and
// retirement need the native directory generation, and both run on its disk.
pub(super) fn pending(source: &Source, native: &str) -> io::Result<bool> {
    let root = HeldFolder::open(&source.home)?;
    let Some((file, facts)) = root.open_isolated_file(&source.home, &marker(source))? else {
        return Ok(false);
    };
    check(facts.size <= 128 * 1024)?;
    let saved: Receipt = serde_json::from_reader(file.take(facts.size + 1))?;
    check(saved.source == source.native)?;
    Ok(saved.claim.native.to_string() == native)
}
