//! Reserving a checkout before its session exists. The provider needs a real working folder
//! to copy into. The tree stays in creating until the new session and its history commit.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::io;
use std::path::{Path, PathBuf};

use notify::Watcher;
use sidekicks_contracts::git::shared::GitRefName;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::mount::RepoMountId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_contracts::worktree::lifecycle::WorktreeId;
use sidekicks_platforms::{HeldFolder, PathRules, path_from_program_output};
use sidekicks_store::events::session::appender::{
    SessionEventDraft, SessionEventDraftError, SessionEventLinkage,
};

use super::{
    CreateWorktreeInput, MadeTree, NameCollision, WorktreeCreationError, WorktreeCreator,
    WorktreeNameRequest, branch_ref_name, event_input, with_undo_failures,
};
use crate::git::index_objects::{read_git_mode, read_stage_entry};
use crate::git::process::version::GitFeature;
use crate::git::process::{GitCall, GitRunner, in_folder};
use crate::git::turn_snapshot::capture::split_nul_terminated_listing_bytes;
use crate::git::turn_snapshot::command_capture::TreeEntry;
use crate::git::turn_snapshot::command_capture::before_images::BeforeImages;
use crate::git::turn_snapshot::command_capture::evidence::{conversions, tree_entries};
use crate::git::turn_snapshot::folder_work::OwnerFolderWork;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;
use crate::git::turn_snapshot::source::{CheckoutIdentity, CheckoutSource};
use crate::git::turn_snapshot::uncommitted_work::{RestoreTarget, is_kept};
use crate::git::worktree::event_emitter::creation_drafts;
use crate::git::worktree::naming::suggest_tail_for;
use crate::git::worktree::rows::{AttachedMountRow, CreationWrite};
use crate::trust_envelope::linux_suffix;
use crate::wsl::distribution_place;

mod line_endings;
mod transfer;
pub(in crate::git) use line_endings::unconverted_paths;
use line_endings::{Blob, CheckoutRules, Conversion, LineEndings, attributes_call, split_action};

/// Project the checkout's default file permissions without changing the folder.
pub(in crate::git) fn root_creation_mode(root: &Path) -> Option<u32> {
    HeldFolder::open(root)
        .ok()?
        .creation_mode(0o777)
        .ok()
        .flatten()
}

/// Apply Git's executable bit to the creation mode allowed by the parent.
pub(in crate::git) fn checkout_mode(entry: &TreeEntry, mode: u32) -> u32 {
    if entry.mode == 0o100_644 {
        mode & PathRules::WRITABLE_FILE_MODE
    } else {
        mode
    }
}

/// A made checkout whose session has yet to be recorded. Append its binding in the session's
/// birth or call [`WorktreeCreator::discard_fork`] when the birth fails.
pub struct ForkWorktree {
    input: CreateWorktreeInput,
    mount: AttachedMountRow,
    tree: MadeTree,
    conversions: HashMap<String, Conversion>,
}

/// The freshly created tree and the exact registration that may receive a fork's files.
#[derive(serde::Serialize, serde::Deserialize)]
pub struct ForkRestore {
    target: RestoreTarget,
    common: PathBuf,
    conversions: HashMap<String, Conversion>,
}

/// Writes by setup, checkout hooks or another editor take priority over fork restoration.
pub struct ForkChanges {
    kept: BTreeSet<PathBuf>,
    tracked: HashMap<PathBuf, (String, u32)>,
}

impl ForkChanges {
    /// Whether the checkout-relative path overlaps a later change.
    pub fn protects(&self, path: &Path) -> bool {
        is_kept(&self.kept, path)
            || (self.tracked.contains_key(path)
                && path
                    .ancestors()
                    .skip(1)
                    .any(|parent| self.kept.contains(&parent.join(".gitattributes"))))
    }

    /// The expected digest and checkout mode. An unprotected path with no
    /// entry here must still be absent from the destination.
    pub fn original(&self, path: &Path) -> Option<&(String, u32)> {
        self.tracked.get(path)
    }
}

impl ForkRestore {
    /// The destination on the filesystem owning the fork.
    pub fn folder(&self) -> &Path {
        &self.target.tree
    }

    /// Confirm that files omitted from the plan because their modes
    /// already matched will inherit the same permissions in the fork.
    pub fn matches_creation_mode(&self, expected: u32) -> bool {
        self.require_original().is_ok() && root_creation_mode(self.folder()) == Some(expected)
    }

    /// Check the original commit, then read local changes and recheck the
    /// branch and owner. The live index may already contain another writer's
    /// edits. Only the original tree can prove expected bytes and absences.
    /// Fails on a changed checkout or an incomplete Git reading.
    pub async fn changes(
        &self,
        git: &GitRunner,
        work: &OwnerFolderWork,
        requested: HashSet<PathBuf>,
    ) -> io::Result<ForkChanges> {
        self.target
            .verify(git, None)
            .await
            .map_err(io::Error::other)?;
        let mut changes = ForkChanges {
            kept: BTreeSet::new(),
            tracked: HashMap::new(),
        };
        if requested.is_empty() {
            return Ok(changes);
        }
        let head = &self.target.head;
        let mut arguments = USE_REPLACE_REFS_PIN.to_vec();
        arguments.extend(["ls-tree", "-r", "-z", "--full-tree", head.as_str(), "--"]);
        let call = GitCall::read(in_folder(self.folder(), &arguments))
            .with_environment("GIT_ALLOW_PROTOCOL", "");
        let output = git.run(None, call).await.map_err(io::Error::other)?;
        if !output.stderr.is_empty() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut tracked = HashMap::new();
        let mut attributes = HashMap::new();
        tree_entries(&output.stdout, head.len(), |path, entry| {
            if path.ends_with(".gitattributes") {
                attributes.insert(path.clone(), entry.clone());
            }
            if !entry.is_regular_file() {
                changes.kept.insert(path);
            } else if requested.contains(&path) {
                tracked.insert(path, entry);
            }
            Ok(())
        })
        .map_err(io::Error::other)?;
        if !tracked.is_empty() {
            let conversions = self
                .check_conversions(git, &tracked, attributes, &mut changes.kept)
                .await?;
            tracked.retain(|path, _| !is_kept(&changes.kept, path));
            let ids: HashSet<_> = tracked.values().map(|entry| entry.object.clone()).collect();
            let digests =
                BeforeImages::in_checkout(git, None, self.folder(), ids.into_iter().collect())
                    .await
                    .map_err(io::Error::other)?
                    .digests(work, Blob::measure)
                    .await?;
            let automatic = self
                .automatic_endings(git, &tracked, &digests, &conversions)
                .await?;
            let root = self.folder().to_owned();
            changes = work
                .run_blocking(move || {
                    // Git requests 0777 for executable files and 0666 for others.
                    // The parent can affect which bits survive creation.
                    let mut modes = HashMap::new();
                    for (path, entry) in tracked {
                        let parent = path.parent().expect("a checked checkout path has a parent");
                        let mode = *modes.entry(parent.to_owned()).or_insert_with(|| {
                            let folder = HeldFolder::open_beneath(&root, parent).ok().flatten()?;
                            folder.creation_mode(0o777).ok().flatten()
                        });
                        if let Some(blob) = digests.get(&entry.object)
                            && let Some(conversion) = conversions.get(&path)
                            && let Some(digest) = blob
                                .checkout_digest(*conversion, automatic.get(&entry.object).copied())
                            && let Some(mode) = mode
                        {
                            changes
                                .tracked
                                .insert(path, (digest.to_owned(), checkout_mode(&entry, mode)));
                        } else {
                            changes.kept.insert(path);
                        }
                    }
                    changes
                })
                .await?;
        }
        changes.kept.extend(
            self.target
                .changed_paths(git)
                .await
                .map_err(io::Error::other)?,
        );
        Ok(changes)
    }

    // A hook may have edited both a file and its attributes. Only accept
    // index entries that still agree with the original tree, including
    // every applicable .gitattributes. The final status read also protects
    // unstaged edits to these files.
    async fn check_conversions(
        &self,
        git: &GitRunner,
        tracked: &HashMap<PathBuf, TreeEntry>,
        mut attributes: HashMap<PathBuf, TreeEntry>,
        kept: &mut BTreeSet<PathBuf>,
    ) -> io::Result<HashMap<PathBuf, (Conversion, Conversion)>> {
        let formatted = git
            .version(None, GitFeature::AttributeSource)
            .await
            .map_err(io::Error::other)?
            .has(GitFeature::AttributeSource);
        // Ask Git for its resolved attribute action. Unlike --eol, the
        // eolattr field alone reads no file contents to count line endings.
        let format = if formatted {
            "--format=%(eolattr)%x09%(objectmode) %(objectname) %(stage)%x09%(path)"
        } else {
            "--stage"
        };
        let mut args = USE_REPLACE_REFS_PIN.to_vec();
        args.extend(["ls-files", "-z", "--full-name", format]);
        let listing = GitCall::read(in_folder(self.folder(), &args))
            .with_environment("GIT_ALLOW_PROTOCOL", "")
            .with_environment("GIT_ATTR_SOURCE", self.target.head.as_str());
        let paths = tracked.keys().filter_map(|path| path.to_str());
        let filters = attributes_call(self.folder(), &self.target.head, formatted, paths);
        let (index, reply, defaults) = futures::future::join3(
            git.run(None, listing),
            git.run(None, filters),
            LineEndings::read(git, None, self.folder()),
        )
        .await;
        let index = index.map_err(io::Error::other)?;
        let reply = reply.map_err(io::Error::other)?;
        let defaults = defaults?;
        if !index.stderr.is_empty()
            || !reply.stderr.is_empty()
            || (!index.stdout.is_empty() && !index.stdout.ends_with(&[0]))
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        conversions(&reply.stdout, |path, key, _| {
            // Only Git's own eolattr can disambiguate e.g. text=unset
            // from -text. On older Git protect every conversion.
            if !formatted || !matches!(key, b"text" | b"eol" | b"crlf") {
                kept.insert(path_from_program_output(path.to_vec())?);
            }
            Ok(())
        })?;
        let mut verified = HashMap::new();
        for row in split_nul_terminated_listing_bytes(&index.stdout) {
            let (eol, stage) = if formatted {
                split_action(row)?
            } else {
                (&[][..], row)
            };
            let entry = read_stage_entry(stage).ok_or(io::ErrorKind::InvalidData)?;
            let path = path_from_program_output(entry.path.to_vec())?;
            let matches = |original: &TreeEntry| {
                entry.stage == 0
                    && entry.object == original.object
                    && read_git_mode(entry.mode.as_bytes()) == Some(original.mode)
            };
            if path.ends_with(".gitattributes")
                && !attributes.remove(&path).as_ref().is_some_and(matches)
            {
                kept.insert(path.clone());
            }
            if let Some(original) = tracked.get(&path) {
                let initial = self.conversions.get(&PathRules::NATIVE.posix_form(&path));
                if matches(original)
                    && let Some(initial) = initial
                    && let Some(current) = defaults.action(eol)
                    && verified.insert(path.clone(), (*initial, current)).is_none()
                {
                    continue;
                }
                kept.insert(path);
            }
        }
        kept.extend(attributes.into_keys());
        kept.extend(
            tracked
                .keys()
                .filter(|path| !verified.contains_key(*path))
                .cloned(),
        );
        Ok(verified)
    }

    /// Recheck the registration before publishing one path. Blocks and fails on a changed pair.
    pub fn require_original(&self) -> io::Result<()> {
        self.target
            .registration
            .require_pair(self.folder(), &self.common)
    }
}

impl ForkWorktree {
    /// The checkout-relative name Git expects. A guest backslash stays a
    /// literal part of the name even on a Windows host.
    pub fn git_name(place: Option<&Place>, root: &Path, path: &str) -> Option<String> {
        if distribution_place(place).is_some() {
            let name = linux_suffix(path, root.to_str()?)?.strip_prefix('/')?;
            return name
                .split('/')
                .all(|part| {
                    !matches!(part, "" | "." | "..")
                        && !part.eq_ignore_ascii_case(crate::git::GIT_ENTRY_NAME)
                })
                .then(|| name.to_owned());
        }
        let name = Path::new(path).strip_prefix(root).ok()?;
        crate::git::is_checkout_path(name).then(|| PathRules::NATIVE.posix_form(name))
    }

    /// The id the new session can return to its caller.
    pub fn id(&self) -> WorktreeId {
        self.input.worktree_id
    }

    /// Where to open the provider's conversation and put back the fork's files.
    pub fn folder(&self) -> &Path {
        &self.tree.name.folder_path
    }

    fn same_mount(&self, place: Option<&Place>, mount: RepoMountId) -> bool {
        self.mount.place.as_ref() == place && self.mount.id == mount
    }

    /// Restrict the pending tree to its original project and place before dispatching file work.
    pub fn restore_target(&self, place: Option<&Place>, mount: RepoMountId) -> Option<ForkRestore> {
        if !self.same_mount(place, mount) {
            return None;
        }
        Some(ForkRestore {
            target: RestoreTarget {
                tree: self.folder().to_path_buf(),
                registration: self.tree.claim.registration.clone(),
                head: self.tree.base.commit.as_str().to_owned(),
                branch: self.tree.name.branch_name.as_str().to_owned(),
            },
            common: self.mount.common.clone()?,
            conversions: self.conversions.clone(),
        })
    }

    /// Bind inherited history to this pending registration before its birth write.
    /// An existing session's normal admission will require the same identity.
    pub async fn capture_source(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        mount: RepoMountId,
    ) -> io::Result<CheckoutSource> {
        if !self.same_mount(place, mount) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let root = self.folder();
        let common = self
            .mount
            .common
            .as_deref()
            .ok_or(io::ErrorKind::InvalidData)?;
        let mut identity =
            CheckoutIdentity::sample(git, self.mount.place.as_ref(), root, root, Some(common))
                .await?;
        identity.bind(&self.tree.claim.registration)?;
        Ok(CheckoutSource::admitted(
            root.to_owned(),
            root.to_owned(),
            Some(common.to_owned()),
            Some(self.id()),
            Box::new(identity),
        ))
    }

    /// Rechecks the verified checkout after a wait for the provider or restore.
    /// Fails if the original tree or its mounted repository changed.
    pub async fn require_current(&self, git: &GitRunner) -> Result<(), WorktreeCreationError> {
        self.tree.require_current(git, &self.mount).await
    }

    /// Records the tree and transitions it to ready with the session, preserving the sequence
    /// numbers of the log prefix already in `appends`.
    pub fn append_binding(
        &self,
        appends: &mut Vec<(SessionEventDraft, SessionEventLinkage)>,
    ) -> Result<(), SessionEventDraftError> {
        let (created, bound) = creation_drafts(
            event_input(&self.input, self.id()),
            None,
            self.folder(),
            self.input
                .base_ref
                .as_ref()
                .expect("a fork starts from a selected commit"),
        )?;
        appends.push((created, SessionEventLinkage::default()));
        appends.push((
            bound,
            SessionEventLinkage {
                transactional_prelude: vec![self.tree.write(
                    CreationWrite::Bind,
                    &self.id(),
                    &self.mount,
                )],
                ..SessionEventLinkage::default()
            },
        ));
        Ok(())
    }
}

impl<W: Watcher + Send + 'static> WorktreeCreator<W> {
    /// Suggests a branch from the selected turn's prompt in the parent session's name pattern.
    pub async fn fork_name(
        &self,
        repo_mount_id: &RepoMountId,
        parent_id: &SessionId,
        prompt: &str,
    ) -> Result<GitRefName, WorktreeCreationError> {
        let mut tail = suggest_tail_for(prompt);
        if tail.is_empty() {
            tail.push_str("fork");
        }
        let (plan, ordinal) = self.free_name_plan(repo_mount_id, parent_id, tail).await?;
        Ok(branch_ref_name(&plan.name_at(ordinal)))
    }

    /// Makes a fork's checkout at the source commit. The same name reservation and startup
    /// cleanup apply until the fork's first write binds the tree.
    pub async fn prepare_fork(
        &self,
        session_id: SessionId,
        repo_mount_id: RepoMountId,
        branch_name: GitRefName,
        base_ref: GitRefName,
        paths: Vec<String>,
    ) -> Result<ForkWorktree, WorktreeCreationError> {
        let worktree_id = WorktreeId::try_from(mint_uuid_v7()).expect("a minted tree id");
        let input = CreateWorktreeInput {
            cancel_before_queue: None,
            worktree_id,
            session_id,
            repo_mount_id,
            run_id: None,
            name: WorktreeNameRequest::BranchName(branch_name.as_str().to_owned()),
            on_collision: NameCollision::Suffix,
            base_ref: Some(base_ref),
            carry_uncommitted_from: None,
            actor: None,
            correlation_id: None,
        };
        let mount = self
            .deps
            .worktrees
            .require_attached_mount(&repo_mount_id)
            .await
            .map_err(WorktreeCreationError::Mount)?;
        let base_ref = self
            .resolve_base_ref(&mount, input.base_ref.as_ref())
            .await?;
        let rules =
            CheckoutRules::before_add(&self.deps.git, &mount, base_ref.as_str(), paths).await;
        let tree = self
            .begin_tree(&input, &mount, &base_ref, None, None)
            .await?;
        let conversions = if tree.base.commit.as_str() == base_ref.as_str() {
            rules.before_setup(&self.deps.git, &mount, &tree).await
        } else {
            HashMap::new()
        };
        let pending = ForkWorktree {
            input,
            mount,
            tree,
            conversions,
        };
        if let Err(error) = self
            .setup_tree(&pending.input, &pending.mount, &pending.tree)
            .await
        {
            return Err(with_undo_failures(error, self.discard_fork(pending).await));
        }
        Ok(pending)
    }

    /// Releases the name and branch when a fork fails before its first write.
    pub async fn discard_fork(&self, pending: ForkWorktree) -> Vec<Box<dyn Error + Send + Sync>> {
        self.deps.setup.forget(&pending.id());
        self.record_create_failure(&pending.mount, &pending.tree, &pending.id())
            .await
    }
}
