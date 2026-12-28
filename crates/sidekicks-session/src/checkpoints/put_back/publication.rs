//! A replacement first moves the exact original to a reserved sibling. Publication and
//! return both require a vacant name. A restart reconciles that reservation before
//! attempting another copy, so a lost reply cannot turn a subsequent edit into a target.

use std::cell::Cell;
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read as _, Seek as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::session::restore::SessionRestoreSkipReason as Skip;
use sidekicks_platforms::{
    DirectoryIdentity, HeldFolder, HeldTemporary, entry_identity, file_mode_of,
    is_regular_write_stage, retain_file_attributes,
};
use sidekicks_std::file::{checked_file_digest, same_contents, same_prefix};
use sidekicks_std::missing_entry::MissingEntry as _;
use sidekicks_std::random_hex::random_hex;
use sidekicks_workspace::git::diff::checkout_head;
use sidekicks_workspace::git::diff::working::{committed_paths, unmerged_paths};
use sidekicks_workspace::git::process::GitRunner;

use super::preparation::{Eligible, PathWork, Proof, RETRY_BUDGET, retry_busy};
use super::progress::{Batch, Change, PathState, Step};
use super::{CaptureRoot, CheckpointVersionContent, FilePlan, ForkChanges, ForkRestore};

const CLAIM_PREFIX: &str = ".sidekicks-undo-";

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Stage {
    parent: DirectoryIdentity,
    claim: Option<String>,
    claim_directory: Option<DirectoryIdentity>,
    copy: Option<Payload>,
    admitted: bool,
    pub(super) withdrawing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
struct Payload {
    name: String,
    directory: Option<DirectoryIdentity>,
    initial: Proof,
    prepared: Option<Proof>,
}

// Compare a newly observed commit only once, and keep all paths it protects.
// An index conflict can appear without a commit, so read the exact path again.
struct GitCheck<'a> {
    git: &'a GitRunner,
    head: Option<GitObjectId>,
    protected: HashSet<PathBuf>,
}

impl GitCheck<'_> {
    fn check(&mut self, work: &PathWork<'_>) -> io::Result<()> {
        if !work.plan.is_git {
            return Ok(());
        }
        tokio::runtime::Handle::current().block_on(async {
            let root = work.target;
            let head = checkout_head(self.git, None, root)
                .await
                .map_err(io::Error::other)?;
            if head != self.head {
                let paths =
                    committed_paths(self.git, None, root, self.head.as_ref(), head.as_ref())
                        .await
                        .map_err(io::Error::other)?;
                self.protected.extend(paths.into_iter().map(PathBuf::from));
                self.head = head;
            }
            if self.protected.contains(work.relative) {
                return Err(io::Error::other(Skip::BranchMovedByCommand.label()));
            }
            if !unmerged_paths(self.git, None, root, Some(work.relative))
                .await
                .map_err(io::Error::other)?
                .is_empty()
            {
                return Err(io::Error::other(Skip::Unmerged.label()));
            }
            Ok(())
        })
    }
}

impl FilePlan {
    pub(in crate::checkpoints) fn publish(
        &self,
        git: &GitRunner,
        data: &CaptureRoot,
        fork: Option<&(ForkRestore, ForkChanges)>,
        batch: &mut Batch,
        mut record: Option<&mut dyn FnMut(Change) -> io::Result<()>>,
    ) -> io::Result<Vec<String>> {
        if self.versions.len() != batch.paths.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        data.verify()?;
        let mut failures = Vec::new();
        let excluded = self.excluded_paths();
        let mut budget = RETRY_BUDGET;
        let mut git = GitCheck {
            git,
            head: batch.head.clone(),
            protected: HashSet::new(),
        };
        for (index, (stored, state)) in self.versions.iter().zip(&mut batch.paths).enumerate() {
            if !matches!(state, PathState::Pending(..)) {
                continue;
            }
            let refused = Cell::new(false);
            let mut update = |state: &mut PathState, step: Step| {
                if let Some(record) = &mut record
                    && let Err(error) = record(Change {
                        index,
                        step: step.clone(),
                    })
                {
                    refused.set(true);
                    return Err(io::Error::other(error));
                }
                state.advance(step)
            };
            let result = retry_busy(&mut budget, || {
                if refused.get() {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let PathState::Pending(eligible, pending) = state else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                let work = match self.select_path(data, &stored.version, fork, &excluded)? {
                    Ok(work) => work,
                    Err(reason) if pending.is_none() => return Ok(Step::Skipped(reason)),
                    Err(reason) => return Err(io::Error::other(reason.label())),
                };
                if let Some(stage) = pending.clone() {
                    let previous = eligible.clone();
                    let step = work.reconcile(&previous, &stage, &mut git, || {
                        update(state, Step::Withdrawing)
                    })?;
                    if !matches!(step, Step::Released(_)) {
                        return Ok(step);
                    }
                    update(state, step)?;
                }
                let PathState::Pending(eligible, None) = state else {
                    return Err(io::ErrorKind::InvalidData.into());
                };
                let eligible = eligible.clone();
                let result = work.replace(&eligible, &mut git, |step| update(state, step));
                // On a failed write return a claimed file now, even when there
                // will be no retry. A lost completion can already be a success.
                if result.is_err()
                    && !refused.get()
                    && let PathState::Pending(_, Some(stage)) = state
                {
                    let stage = stage.clone();
                    let step = work.reconcile(&eligible, &stage, &mut git, || {
                        update(state, Step::Withdrawing)
                    })?;
                    if !matches!(step, Step::Released(_)) {
                        return Ok(step);
                    }
                    update(state, step)?;
                }
                result
            });
            match result {
                Ok(step) => update(state, step)?,
                Err(error) if refused.get() => return Err(error),
                Err(error) => {
                    let path = Path::new(stored.version.path.as_str());
                    let path = fork
                        .and_then(|(fork, _)| {
                            path.strip_prefix(self.checkout_root.as_ref()?)
                                .ok()
                                .map(|relative| fork.folder().join(relative))
                        })
                        .unwrap_or_else(|| path.to_owned());
                    failures.push(state.failure_at(&path, &error));
                }
            }
        }
        if let Err(error) = self.verify_result(data, fork, batch) {
            failures.push(error.to_string());
        }
        Ok(failures)
    }

    // A lost aggregate reply can follow the last durable path. Verify its
    // bindings again without opening any completed target a second time.
    fn verify_result(
        &self,
        data: &CaptureRoot,
        fork: Option<&(ForkRestore, ForkChanges)>,
        batch: &Batch,
    ) -> io::Result<()> {
        let mut checked = HashSet::new();
        for (stored, state) in self.versions.iter().zip(&batch.paths) {
            if !matches!(state, PathState::Restored { .. }) {
                continue;
            }
            let origins = self
                .origins
                .get(&stored.version.path)
                .filter(|origins| !origins.is_empty())
                .ok_or_else(|| io::Error::other(Skip::DirectoryMoved.label()))?;
            for index in origins {
                if checked.insert(*index) {
                    self.sources
                        .get(*index)
                        .ok_or(io::ErrorKind::InvalidData)?
                        .source
                        .require_original()?;
                }
            }
        }
        if let Some((fork, _)) = fork {
            fork.require_original()?;
        }
        data.verify()
    }
}

impl PathState {
    #[expect(
        clippy::unnecessary_debug_formatting,
        reason = "Both recovery paths must preserve non-UTF-8 bytes in a native fork root"
    )]
    pub(super) fn failure_at(&self, path: &Path, error: &dyn std::fmt::Display) -> String {
        if let Self::Pending(_, Some(stage)) = self
            && stage.admitted
            && let Some(name) = stage.claim.as_deref()
        {
            return format!(
                "{path:?} ({error}). Check for the original at {:?}.",
                path.with_file_name(name)
            );
        }
        format!("{path:?} ({error})")
    }
}

impl PathWork<'_> {
    fn replace(
        &self,
        eligible: &Eligible,
        git: &mut GitCheck<'_>,
        mut record: impl FnMut(Step) -> io::Result<()>,
    ) -> io::Result<Step> {
        if !self.plan.matches_links(self.data, &self.version.path)
            || !self.matches_original(eligible, self.name, false)?
        {
            return Ok(Step::Skipped(Skip::ChangedSinceCapture));
        }
        if eligible.saved.is_none() && eligible.original.is_none() {
            git.check(self)?;
            self.require_original()?;
            return Ok(Step::Restored(None));
        }
        let parent = self.destination(eligible)?;
        if eligible.satisfied {
            git.check(self)?;
            self.verify_published(&parent, eligible, None)?;
            return Ok(Step::Restored(None));
        }
        let original = parent.open_isolated_file(&self.folder, self.name)?;
        if original.as_ref().map(|(_, facts)| *facts) != eligible.original.map(|proof| proof.facts)
        {
            return Ok(Step::Skipped(Skip::ChangedSinceCapture));
        }
        let original = original.as_ref().map(|(file, _)| file);
        let mut copy = eligible
            .saved
            .map(|_| HeldTemporary::create_copy(&parent, &self.folder, original))
            .transpose()?;
        let mut stage = Stage {
            parent: DirectoryIdentity::read(&self.folder)?,
            claim: original
                .map(|_| random_hex(16).map(|id| format!("{CLAIM_PREFIX}{id}")))
                .transpose()
                .map_err(io::Error::other)?,
            claim_directory: None,
            copy: copy.as_ref().map(Payload::new).transpose()?,
            admitted: false,
            withdrawing: false,
        };
        stage.verify(self, &parent, eligible)?;
        if let Some(name) = &stage.claim {
            stage.claim_directory = parent.reserve_claim(&self.folder, Path::new(name))?;
        }
        if let Err(error) = record(Step::Reserved(Box::new(stage.clone()))) {
            stage.discard_empty_claim(self, &parent)?;
            return Err(error);
        }
        let mut ready = None;
        if let Some(copy) = &mut copy {
            let mut writer = copy.begin_copy()?;
            let source = self.saved(eligible)?;
            let expected = eligible.saved.ok_or(io::ErrorKind::InvalidData)?;
            if io::copy(&mut (&source).take(expected.facts.size), &mut writer)?
                != expected.facts.size
                || Proof::read(&source)? != expected
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            copy.finish_copy(eligible.mode, original)?;
            let held = retain_file_attributes(copy.file())?;
            let proof = Proof::read(&held)?;
            let mut staged = copy.file();
            staged.rewind()?;
            self.verify_saved(staged, proof, eligible)?;
            ready = Some((held, proof));
        }
        parent.flush(&self.folder)?;
        let prepared = ready.as_ref().map(|(_, proof)| *proof);
        stage.ready(prepared)?;
        let check = || {
            self.require_original()?;
            parent.require_identity(&self.folder, stage.parent)?;
            if let Some((file, observed)) = &ready {
                if Proof::read(file)? != *observed {
                    return Err(io::ErrorKind::InvalidData.into());
                }
                if matches!(
                    self.version.content,
                    CheckpointVersionContent::Shadow { .. }
                ) {
                    self.saved(eligible)?;
                }
            }
            Ok::<_, io::Error>(())
        };
        check()?;
        if !self.matches_original(eligible, self.name, false)? {
            return Err(io::Error::other(Skip::ChangedSinceCapture.label()));
        }
        record(Step::Ready(prepared))?;
        git.check(self)?;
        if let (Some(file), Some(claim)) = (original, stage.claim.as_deref()) {
            parent.claim_regular_file_while(
                &self.folder,
                self.name,
                file,
                Path::new(claim),
                stage.claim_directory,
                || {
                    check()?;
                    if Proof::read(file)? != eligible.original.ok_or(io::ErrorKind::InvalidData)? {
                        return Err(io::ErrorKind::InvalidData.into());
                    }
                    Ok(())
                },
            )?;
            parent.flush(&self.folder)?;
        }
        if let Some(copy) = copy {
            copy.publish_copy_while(&parent, self.name, || {
                check()?;
                stage.check_claim(self, &parent, eligible)
            })?;
        }
        drop(ready);
        self.complete(&parent, eligible, &stage)
    }

    fn saved(&self, eligible: &Eligible) -> io::Result<File> {
        let file = self.saved_file()?;
        if Some(Proof::read(&file)?) != eligible.saved {
            return Err(io::Error::other("The saved file changed."));
        }
        Ok(file)
    }

    // A saved copy has its own digest. A large shadow is compared by streaming
    // the clone itself and checking its selected handle again after the read.
    fn verify_saved(&self, file: &File, proof: Proof, eligible: &Eligible) -> io::Result<()> {
        let saved = eligible.saved.ok_or(io::ErrorKind::InvalidData)?;
        if proof.facts.size != saved.facts.size || file_mode_of(file)? != eligible.mode {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let matches = match &self.version.content {
            CheckpointVersionContent::Copy { hash, .. } => {
                checked_file_digest(file, proof.facts, eligible.mode)?.as_deref()
                    == Some(hash.as_str())
            }
            CheckpointVersionContent::Shadow { shadow_id, .. } => {
                let clone = self.plan.open_clone(self.data, *shadow_id)?;
                let same = Proof::read(&clone.file)? == saved && same_contents(file, &clone.file)?;
                clone.verify()?;
                same
            }
            CheckpointVersionContent::Created | CheckpointVersionContent::NotKept { .. } => false,
        };
        if !matches || Proof::read(file)? != proof {
            return Err(io::Error::other("The restored file changed."));
        }
        Ok(())
    }

    // The visible target is authoritative. Prove both the exact stage and
    // its intended result before releasing the original.
    fn verify_published(
        &self,
        parent: &HeldFolder,
        eligible: &Eligible,
        payload: Option<&Payload>,
    ) -> io::Result<Option<Proof>> {
        self.require_original()?;
        parent.flush(&self.folder)?;
        let published = match (
            parent.open_isolated_file(&self.folder, self.name)?,
            eligible.saved,
        ) {
            (None, None) => None,
            (Some((file, facts)), Some(_)) => {
                let proof = Proof::read(&file)?;
                self.verify_saved(&file, proof, eligible)?;
                if payload.is_some_and(|copy| !copy.owns(proof))
                    || proof.facts != facts
                    || entry_identity(&self.folder.join(self.name))?.identity != facts.identity
                {
                    return Err(io::Error::other("The restored file changed."));
                }
                Some(proof)
            }
            _ => return Err(io::Error::other("The restored path changed.")),
        };
        self.require_original()?;
        parent.require_named_entry(&self.folder)?;
        Ok(published)
    }

    fn complete(
        &self,
        parent: &HeldFolder,
        eligible: &Eligible,
        stage: &Stage,
    ) -> io::Result<Step> {
        self.verify_published(parent, eligible, stage.copy.as_ref())?;
        if let Some(name) = stage.claim.as_deref()
            && entry_identity(&self.folder.join(name))
                .none_if_missing()?
                .is_some()
        {
            parent.retire_copy_while(
                &self.folder,
                Path::new(name),
                stage.claim_directory,
                |file, facts| {
                    self.require_original()?;
                    if !self.matches_file(eligible, file, true)?
                        || Proof::read(file)?.facts != facts
                    {
                        return Err(Stage::conflict());
                    }
                    Ok(())
                },
            )?;
        }
        let published = self.verify_published(parent, eligible, stage.copy.as_ref())?;
        Ok(Step::Restored(published.filter(|_| {
            matches!(
                self.version.content,
                CheckpointVersionContent::Shadow { .. }
            )
        })))
    }

    fn reconcile(
        &self,
        eligible: &Eligible,
        stage: &Stage,
        git: &mut GitCheck<'_>,
        withdraw: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<Step> {
        let _selected = self.selected_parent(eligible)?;
        let parent = HeldFolder::open_stored(self.target, &self.folder)?;
        stage.verify(self, &parent, eligible)?;
        let target = parent.open_isolated_file(&self.folder, self.name)?;
        let published = stage.may_have_published()
            && match (&stage.copy, &target) {
                (None, None) => true,
                (Some(copy), Some((file, _))) => copy.owns(Proof::read(file)?),
                _ => false,
            };
        if published {
            stage.retire_payload(self, &parent, eligible, None, withdraw)?;
            return self.complete(&parent, eligible, stage);
        }
        let claimed = stage.original(self, &parent)?;
        if claimed.is_some() {
            if target.is_some() {
                return Err(Stage::conflict());
            }
            git.check(self)?;
        }
        let payload = stage.retire_payload(self, &parent, eligible, claimed.as_ref(), withdraw)?;
        if claimed.is_some() && !payload {
            // A missing payload may have been published and then deleted.
            return Err(Stage::conflict());
        }
        // Without the unpublished payload, a later edit or deletion can hide
        // a completed replacement. A removal has no payload by design and
        // can still be ruled out if the original itself remains in place.
        let uncertain = stage.may_have_published() && !payload;
        if uncertain {
            let (None, Some(original), Some((file, _))) = (&stage.copy, eligible.original, &target)
            else {
                return Err(Stage::conflict());
            };
            if !original.identifies(Proof::read(file)?) {
                return Err(Stage::conflict());
            }
        }
        stage.discard_empty_claim(self, &parent)?;
        parent.flush(&self.folder)?;
        if !self.matches_original(eligible, self.name, !uncertain)? {
            return Ok(Step::Skipped(Skip::ChangedSinceCapture));
        }
        let returned = parent
            .open_isolated_file(&self.folder, self.name)?
            .map(|(file, _)| Proof::read(&file))
            .transpose()?;
        Ok(Step::Released(returned))
    }
}

impl Stage {
    pub(super) fn may_have_published(&self) -> bool {
        self.admitted && !self.withdrawing
    }

    // The writer's close can settle timestamps. Apply the same ownership
    // check as the final read, even to progress received over a guest stream.
    pub(super) fn published(&self, proof: Proof) -> bool {
        self.may_have_published()
            && proof.facts.link_count == 1
            && self.copy.as_ref().is_some_and(|copy| {
                copy.owns(proof)
                    && copy
                        .prepared
                        .is_some_and(|ready| ready.facts.size == proof.facts.size)
            })
    }

    pub(super) fn ready(&mut self, proof: Option<Proof>) -> io::Result<()> {
        if self.admitted || self.withdrawing {
            return Err(io::ErrorKind::InvalidData.into());
        }
        match (&mut self.copy, proof) {
            (Some(copy), Some(proof)) if copy.owns(proof) => copy.prepared = Some(proof),
            (None, None) => {}
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        self.admitted = true;
        Ok(())
    }

    fn original(&self, work: &PathWork<'_>, parent: &HeldFolder) -> io::Result<Option<File>> {
        if let Some(name) = self.claim.as_deref() {
            return parent.claimed_file(&work.folder, Path::new(name), self.claim_directory);
        }
        Ok(None)
    }

    fn discard_empty_claim(&self, work: &PathWork<'_>, parent: &HeldFolder) -> io::Result<()> {
        if let (Some(name), Some(id)) = (self.claim.as_deref(), self.claim_directory)
            && entry_identity(&work.folder.join(name))
                .none_if_missing()?
                .is_some()
        {
            parent.retire_copy_while(&work.folder, Path::new(name), Some(id), |_, _| {
                Err(Self::conflict())
            })?;
        }
        Ok(())
    }

    fn verify(
        &self,
        work: &PathWork<'_>,
        parent: &HeldFolder,
        eligible: &Eligible,
    ) -> io::Result<()> {
        parent.require_identity(&work.folder, self.parent)?;
        if self.claim.is_some() != eligible.original.is_some()
            || self.copy.is_some() != eligible.saved.is_some()
            || self.claim.as_deref().is_some_and(|name| {
                Path::new(name) == work.name
                    || !name.strip_prefix(CLAIM_PREFIX).is_some_and(|id| {
                        id.len() == 32 && id.bytes().all(|byte| byte.is_ascii_hexdigit())
                    })
            })
            || self.copy.as_ref().is_some_and(|copy| {
                !is_regular_write_stage(&copy.name) || Path::new(&copy.name) == work.name
            })
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(())
    }

    fn conflict() -> io::Error {
        io::Error::other("The original file or its replacement changed.")
    }

    fn check_claim(
        &self,
        work: &PathWork<'_>,
        parent: &HeldFolder,
        eligible: &Eligible,
    ) -> io::Result<()> {
        if self.claim.is_some() {
            let file = self.original(work, parent)?.ok_or_else(Self::conflict)?;
            if !work.matches_file(eligible, &file, true)? {
                return Err(Self::conflict());
            }
        }
        Ok(())
    }

    fn retire_payload(
        &self,
        work: &PathWork<'_>,
        parent: &HeldFolder,
        eligible: &Eligible,
        original: Option<&File>,
        withdraw: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<bool> {
        let Some(copy) = &self.copy else {
            return Ok(false);
        };
        let name = Path::new(&copy.name);
        let Some(entry) = entry_identity(&work.folder.join(name)).none_if_missing()? else {
            return Ok(false);
        };
        if entry.identity
            != copy
                .directory
                .map_or(copy.initial.facts.identity, |id| id.identity)
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut found = false;
        parent.retire_copy_while(&work.folder, name, copy.directory, |file, facts| {
            if original.is_some() {
                work.require_checkout()?;
            } else {
                work.require_original()?;
            }
            let proof = Proof::read(file)?;
            if !copy.owns(proof)
                || proof.facts != facts
                || (copy.directory.is_none()
                    && copy.initial.created.is_none()
                    && copy.prepared.is_none()
                    && proof != copy.initial)
            {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if let Some(prepared) = copy.prepared {
                // A completed stage has its own durable proof. Its saved source
                // may have gone offline after the original moved.
                if prepared != proof && !(self.withdrawing && prepared.moved(proof)) {
                    return Err(Self::conflict());
                }
            } else if proof != copy.initial {
                let source = work.saved(eligible)?;
                if facts.size > eligible.saved.ok_or(io::ErrorKind::InvalidData)?.facts.size
                    || !same_prefix(&source, file, facts.size)?
                    || Proof::read(file)? != proof
                    || Some(Proof::read(&source)?) != eligible.saved
                {
                    return Err(io::ErrorKind::InvalidData.into());
                }
            }
            if let Some(original) = original {
                if copy.prepared.is_none() {
                    return Err(Self::conflict());
                }
                let claim = Path::new(self.claim.as_deref().ok_or(io::ErrorKind::InvalidData)?);
                parent.return_claim_while(
                    &work.folder,
                    claim,
                    self.claim_directory,
                    original,
                    work.name,
                    || {
                        work.require_checkout()?;
                        parent.require_identity(&work.folder, self.parent)?;
                        let expected = eligible.original.ok_or(io::ErrorKind::InvalidData)?;
                        let current = Proof::read(original)?;
                        if !expected.identifies(current) {
                            return Err(Self::conflict());
                        }
                        Ok(())
                    },
                )?;
                parent.flush(&work.folder)?;
            }
            // Record withdrawal while the unpublished payload is still locked.
            // Once it is gone, absence alone cannot distinguish a later deletion.
            if self.may_have_published() {
                withdraw()?;
            }
            found = true;
            Ok(())
        })?;
        Ok(found)
    }
}

impl Payload {
    fn new(copy: &HeldTemporary) -> io::Result<Self> {
        let (entry, directory) = copy.copy_entry()?;
        let name = entry
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or(io::ErrorKind::InvalidData)?;
        Ok(Self {
            name: name.to_owned(),
            directory,
            initial: Proof::read(copy.file())?,
            prepared: None,
        })
    }

    fn owns(&self, proof: Proof) -> bool {
        proof.facts.identity == self.initial.facts.identity
            && proof.created == self.initial.created
            && (proof.created.is_some()
                || self.prepared.is_none_or(|prepared| prepared.moved(proof)))
    }
}
