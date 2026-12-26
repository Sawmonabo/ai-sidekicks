//! Git's two linking files. A move may repair one verified pair. A repository-wide
//! repair would also rewrite personal checkouts and unrelated stale records.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_platforms::{
    EntryIdentity, FileFacts, PathRules, RegularFileChange, ReplacementMode, entry_identity,
    file_facts_of, path_from_program_output, real_path, relative_path, replace_regular_file_while,
    resolve_path_against,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::ownership::{
    RegisteredWorktree, RegistrationRead, TreeRegistration, changed, open_link, sample_pair,
};
use super::publication::{IssuedLink, Link, Permit, Publication, publish, staged_matches};
use crate::git::GIT_ENTRY_NAME;
use crate::git::process::GitRunner;
use crate::git::worktree::copies::{self, Task};
use crate::git::worktree::reads::{
    LINKED_RECORDS_FOLDER_NAME, RECORD_COMMONDIR_FILE_NAME, RECORD_GITDIR_FILE_NAME,
    RECORD_LOCK_FILE_NAME, parse_git_file, parse_gitdir, pointer_bytes,
};
use crate::trust_envelope::components_equal;
use crate::wsl::distribution_place;

/// The reciprocal links owned by one checkout and one record.
pub(crate) struct LinkingFiles {
    /// The checkout's .git pointer to its record.
    pub(crate) tree_git_file: String,
    /// The record's gitdir pointer back to the checkout.
    pub(crate) record_gitdir: String,
}

impl LinkingFiles {
    /// Formats resolved paths the same way for a new checkout and a move.
    pub(crate) fn new(rules: PathRules, tree: &str, record: &str, relative: bool) -> Self {
        if relative {
            Self {
                tree_git_file: format!("gitdir: {}\n", relative_path(rules, record, tree)),
                record_gitdir: format!("{}/{GIT_ENTRY_NAME}\n", relative_path(rules, tree, record)),
            }
        } else {
            Self {
                tree_git_file: format!("gitdir: {record}\n"),
                record_gitdir: format!("{}\n", rules.join(tree, GIT_ENTRY_NAME)),
            }
        }
    }
}

/// Read the contents and both stamps from one file. Fail on a changed name or contents.
pub(in super::super) fn read_link(folder: &Path, name: &str) -> io::Result<(FileFacts, Vec<u8>)> {
    let (file, facts) = open_link(folder, name)?.ok_or_else(changed)?;
    let contents = pointer_bytes(&file)?;
    if file_facts_of(&file)? != facts
        || entry_identity(&folder.join(name))?.identity != facts.identity
    {
        return Err(changed());
    }
    Ok((facts, contents))
}

/// Replace the landed checkout's pointer only while its folder, pointer
/// and bytes still match. Return the flushed pointer's facts. Blocks and
/// fails on replacement or write failure.
pub(crate) fn relink_checkout(
    folder: &Path,
    expected: EntryIdentity,
    contents: &str,
    authorize: impl FnOnce(FileFacts, FileFacts) -> io::Result<()>,
) -> io::Result<FileFacts> {
    let check = || {
        if entry_identity(folder)?.identity != expected {
            return Err(changed());
        }
        read_link(folder, GIT_ENTRY_NAME)
    };
    let original = check()?;
    replace_link(
        folder,
        GIT_ENTRY_NAME,
        contents,
        |staged| authorize(original.0, staged),
        || {
            if check()? != original {
                return Err(changed());
            }
            Ok(())
        },
    )
}

/// Two Git linking files read together, with both identities and bytes.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) struct Pair {
    pointer: FileFacts,
    backlink: FileFacts,
    named: Vec<u8>,
    back: Vec<u8>,
}

impl Pair {
    fn read(tree: &Path, record: &Path) -> io::Result<Self> {
        let (pointer, named) = read_link(tree, GIT_ENTRY_NAME)?;
        let (backlink, back) = read_link(record, RECORD_GITDIR_FILE_NAME)?;
        Ok(Self {
            pointer,
            named,
            backlink,
            back,
        })
    }

    fn same_backlink(&self, other: &Self) -> bool {
        self.backlink == other.backlink && self.back == other.back
    }

    fn require(
        &self,
        owner: &TreeRegistration,
        tree: &Path,
        record: &Path,
        lock: Option<&str>,
    ) -> io::Result<()> {
        owner.require_checkout(tree)?;
        if let Some(reason) = lock {
            require_lock(record, reason)?;
        }
        if !components_equal(&real_path(tree)?, tree)
            || !components_equal(&real_path(record)?, record)
            || !owner.owns_record(record)?
            || *self != Self::read(tree, record)?
        {
            return Err(changed());
        }
        Ok(())
    }
}

impl TreeRegistration {
    /// Recheck the admission before publishing a file. Blocks and fails if the
    /// checkout, its Git record or either reciprocal link no longer agrees.
    pub(crate) fn require_pair(&self, tree: &Path, common: &Path) -> io::Result<()> {
        let record = self.record_path(common)?;
        let pair = Pair::read(tree, &record)?;
        let pointer = tree.join(GIT_ENTRY_NAME);
        let named = parse_git_file(&pointer, &pair.named)?.ok_or_else(changed)?;
        let back = parse_gitdir(&record, &pair.back)?.ok_or_else(changed)?;
        if !components_equal(&real_path(&named)?, &record)
            || !components_equal(&real_path(&back)?, &pointer)
        {
            return Err(changed());
        }
        pair.require(self, tree, &record, None)
    }
}

fn require_lock(record: &Path, reason: &str) -> io::Result<()> {
    let (_, locked) = read_link(record, RECORD_LOCK_FILE_NAME)?;
    if locked.strip_suffix(b"\n").unwrap_or(&locked) != reason.as_bytes() {
        return Err(changed());
    }
    Ok(())
}

impl IssuedLink {
    /// Match a guest request to the transfer checked by the host, including a
    /// locked add. A second request must prove the first rename completed.
    pub(super) fn check_request(
        &self,
        transfer: &Transfer,
        prior: Option<&Self>,
        published: bool,
    ) -> io::Result<()> {
        let requested = &transfer.owner.registration;
        let expected = if let Some(previous) = prior {
            if !previous.belongs_to(
                requested,
                &transfer.old,
                &transfer.tree,
                transfer.lock.as_deref(),
            ) || !previous.authorizes(&self.before)
                || (published
                    && (!matches!(previous.link, Link::Backlink)
                        || !matches!(self.link, Link::Pointer)
                        || !previous.published_pair(&self.before)))
            {
                return Err(changed());
            }
            requested.issued(self.before.pointer)
        } else {
            requested.clone()
        };
        if self.tree.as_os_str() != transfer.tree.as_os_str()
            || self.owner.text() != expected.text()
            || self.owner != self.owner.issued(self.before.pointer)
            || self.lock != transfer.lock
            || self.staged.link_count != 1
            || self.staged.size != self.target.len() as u64
            || self.before.pointer.link_count != 1
            || self.before.backlink.link_count != 1
            || self.staged.identity == self.before.pointer.identity
            || self.staged.identity == self.before.backlink.identity
        {
            return Err(changed());
        }

        // The host's path parser cannot interpret a distribution's paths.
        let rules = PathRules::Posix;
        let tree = transfer.tree.to_str().ok_or_else(changed)?;
        let common = transfer.common.to_str().ok_or_else(changed)?;
        let records = rules.join(common, LINKED_RECORDS_FOLDER_NAME);
        let record = rules.join(&records, &requested.git_id);
        let directed = [true, false].into_iter().any(|relative| {
            let links = LinkingFiles::new(rules, tree, &record, relative);
            self.target
                == match self.link {
                    Link::Backlink => links.record_gitdir,
                    Link::Pointer => links.tree_git_file,
                }
        });
        if !directed {
            return Err(changed());
        }
        Ok(())
    }

    /// An answered pointer must be the one just authorized, or the verified
    /// pointer recovered from an earlier attempt without another rename.
    pub(super) fn check_result(
        prior: Option<&Self>,
        published: bool,
        result: Option<FileFacts>,
    ) -> io::Result<Option<FileFacts>> {
        let valid = match (prior, result) {
            (None, _) => result.is_none(),
            (Some(last), None) => published && matches!(last.link, Link::Backlink),
            (Some(last), Some(file)) => match last.link {
                Link::Pointer => {
                    staged_matches(last.staged, file) || (!published && last.before.pointer == file)
                }
                Link::Backlink => last.before.pointer == file,
            },
        };
        if !valid {
            return Err(changed());
        }
        Ok(result)
    }

    // The last acknowledged rename may or may not have happened. In either
    // case the other half of the pair must still match byte for byte.
    fn authorizes(&self, pair: &Pair) -> bool {
        self.before == *pair || self.published_pair(pair)
    }

    fn published_pair(&self, pair: &Pair) -> bool {
        match self.link {
            Link::Backlink => {
                self.before.pointer == pair.pointer
                    && self.before.named == pair.named
                    && staged_matches(self.staged, pair.backlink)
                    && self.target.as_bytes() == pair.back
            }
            Link::Pointer => {
                self.before.same_backlink(pair)
                    && staged_matches(self.staged, pair.pointer)
                    && self.target.as_bytes() == pair.named
            }
        }
    }
}

/// Samples an add stopped before its registration write. The caller has
/// checked the detached commit under this exact Git lock. The pair can
/// still name either side of the repository move. Neither link supplies
/// a new repository location. Fails on an incomplete or unrelated pair.
pub(crate) async fn locked_pair(
    git: &GitRunner,
    place: Option<&Place>,
    tree: &Path,
    old: &Path,
    common: &Path,
    reason: &str,
) -> io::Result<TreeRegistration> {
    if let Some(distribution) = distribution_place(place) {
        let task = Task::LockedPair(tree.into(), old.into(), common.into(), reason.to_owned());
        return copies::request(git, distribution, task).await;
    }
    let pointer = read_within_ceiling(tree, |tree| read_link(tree, GIT_ENTRY_NAME)).await?;
    let named = parse_git_file(Path::new(GIT_ENTRY_NAME), &pointer.1)?.ok_or_else(changed)?;
    let path = resolve_path_against(
        tree.to_str().ok_or_else(changed)?,
        named.to_str().ok_or_else(changed)?,
    )?;
    let suffix = Path::new(LINKED_RECORDS_FOLDER_NAME).join(named.file_name().ok_or_else(changed)?);
    let prior = old.join(&suffix);
    let record = common.join(&suffix);
    if (!components_equal(Path::new(&path), &prior) && !components_equal(Path::new(&path), &record))
        || !components_equal(&resolve_real_path(&record).await?, &record)
    {
        return Err(changed());
    }
    let (owner, _held) = sample_pair(tree, &record, RegistrationRead::Register).await?;
    let tree = tree.to_owned();
    let reason = reason.to_owned();
    read_within_ceiling(&record, move |record| {
        let pair = Pair::read(&tree, record)?;
        pair.require(&owner, &tree, record, Some(&reason))?;
        let (_, root) = read_link(record, RECORD_COMMONDIR_FILE_NAME)?;
        let actual = parse_gitdir(record, &root)?.ok_or_else(changed)?;
        let expected =
            crate::git::worktree::reads::common_folder_of_record(record).ok_or_else(changed)?;
        let points_back = |path: &Path| -> io::Result<bool> {
            Ok(parse_gitdir(path, &pair.back)?
                .is_some_and(|link| components_equal(&link, &tree.join(GIT_ENTRY_NAME))))
        };
        if pair.pointer != pointer.0
            || pair.named != pointer.1
            || !components_equal(&actual, expected)
            || (!points_back(record)? && !points_back(&prior)?)
        {
            return Err(changed());
        }
        Ok(owner)
    })
    .await
}

/// One verified checkout crossing a repository rename.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Transfer {
    /// Last location of the checkout.
    pub(crate) old: PathBuf,
    /// Where the checkout is now.
    pub(crate) tree: PathBuf,
    /// The new repository location.
    pub(crate) common: PathBuf,
    /// The matching Git record at the previous mount.
    pub(crate) owner: RegisteredWorktree,
    /// An interrupted add still needs its exact private Git lock.
    pub(crate) lock: Option<String>,
}

impl Transfer {
    /// Reconnects only this registered tree to a moved repository. Called under
    /// the repository hold. Unrelated and missing records are left alone.
    /// Fails if an owned pair no longer agrees or either link cannot be written.
    pub(crate) async fn relink(
        self,
        git: &GitRunner,
        place: Option<&Place>,
        row: Option<Publication<'_>>,
    ) -> io::Result<Option<FileFacts>> {
        let Some(mut row) = row else {
            if let Some(distribution) = distribution_place(place) {
                return copies::request(git, distribution, Task::RebuildLink(Box::new(self))).await;
            }
            return self.relink_here(Permit::Rebuilding).await;
        };
        if let Some(distribution) = distribution_place(place) {
            return row.exchange(git, distribution, self).await;
        }
        self.relink_here(Permit::Local(&mut row)).await
    }

    /// Rechecks the registered pair on its own disk. Fails if the old
    /// checkout name has been claimed or a link cannot be identified.
    pub(crate) async fn relink_here(self, permit: Permit<'_, '_>) -> io::Result<Option<FileFacts>> {
        let Self {
            owner,
            old,
            tree,
            common,
            lock,
        } = self;
        if matches!(&permit, Permit::Rebuilding)
            && (old.parent() != tree.parent() || owner.common != common || lock.is_some())
        {
            return Err(changed());
        }
        let record = owner.registration.record_path(&common)?;
        let expected = owner.registration.clone();
        if !read_within_ceiling(&record, move |path| expected.owns_record(path))
            .await
            .none_if_missing()?
            .unwrap_or(false)
            || tokio::fs::symlink_metadata(&tree)
                .await
                .none_if_missing()?
                .is_none()
        {
            if permit.prior().is_some() {
                return Err(changed());
            }
            return Ok(None);
        }
        if old != tree
            && tokio::fs::symlink_metadata(&old)
                .await
                .none_if_missing()?
                .is_some()
        {
            return Err(changed());
        }
        owner.repair_links(&old, &tree, &common, permit, lock).await
    }
}

impl RegisteredWorktree {
    /// Repairs a pair after a checkout or its repository moved. Verifies the
    /// original destinations before replacing a link, including on retry.
    /// Fails on ambiguous names, changed identities or a write failure.
    async fn repair_links(
        &self,
        old: &Path,
        new: &Path,
        common: &Path,
        permit: Permit<'_, '_>,
        lock: Option<String>,
    ) -> io::Result<Option<FileFacts>> {
        let writing = self.registration.hold_link_write().await;
        let record = self.registration.record_path(common)?;
        let prior = self.registration.record_path(&self.common)?;
        if !components_equal(&resolve_real_path(&record).await?, &record) {
            return Err(changed());
        }
        let tree = resolve_real_path(new).await?;
        if !components_equal(new, &tree) {
            return Err(changed());
        }
        let target = record.clone();
        let mut pair = read_within_ceiling(&tree, move |tree| Pair::read(tree, &target)).await?;
        let raw = parse_git_file(Path::new(GIT_ENTRY_NAME), &pair.named)?.ok_or_else(changed)?;
        let back = &pair.back;
        let relative = !raw.has_root();
        let text = raw.to_str().ok_or_else(changed)?;
        let points_to = |from: &Path, to: &Path| -> io::Result<bool> {
            let resolved = resolve_path_against(from.to_str().ok_or_else(changed)?, text)?;
            Ok(components_equal(Path::new(&resolved), to))
        };
        let rewrite_pointer = !points_to(&tree, &record)?;
        if rewrite_pointer && matches!(&permit, Permit::Rebuilding) {
            // The pending rebuild names an exact sibling. Its checkout link
            // must survive the rename, even when relative paths are enabled.
            return Err(changed());
        }
        let rewrite_back = parse_gitdir(&record, back)?
            .is_none_or(|path| !components_equal(&path, &tree.join(GIT_ENTRY_NAME)));
        let prior_write = permit.prior();
        let owner = if let Some(issued) = prior_write {
            // Reversing the repository move can leave either link pointing
            // at the former destination. The exact saved pair authorizes
            // only its own retry. Never read a destination from those links.
            if !issued.belongs_to(&self.registration, old, &tree, lock.as_deref())
                || !issued.authorizes(&pair)
            {
                return Err(changed());
            }
            self.registration.issued(pair.pointer)
        } else {
            if !rewrite_pointer && !rewrite_back {
                return Ok(None);
            }
            if (rewrite_pointer && !points_to(old, &prior)?)
                || (rewrite_back
                    && parse_gitdir(&prior, back)?
                        .is_none_or(|path| !components_equal(&path, &old.join(GIT_ENTRY_NAME))))
            {
                return Err(changed());
            }
            self.registration.clone()
        };
        let recovered = prior_write.is_some().then_some(pair.pointer);
        let tree_text = tree.to_str().ok_or_else(changed)?;
        let record_text = record.to_str().ok_or_else(changed)?;
        let forward = LinkingFiles::new(PathRules::NATIVE, tree_text, record_text, relative);
        let relative_back = !path_from_program_output(back.trim_ascii().to_vec())?.has_root();
        let reverse = LinkingFiles::new(PathRules::NATIVE, tree_text, record_text, relative_back);
        let old = old.to_owned();
        publish(permit, move |staged| {
            let _writing = writing;
            let require_current = |pair: &Pair| {
                if old != tree && std::fs::symlink_metadata(&old).none_if_missing()?.is_some() {
                    return Err(changed());
                }
                pair.require(&owner, &tree, &record, lock.as_deref())
            };
            let authorize = |pair: &Pair, link, file| {
                staged.authorize(IssuedLink {
                    // Only the host assigns the scope at the guarded write.
                    checkout_move: None,
                    owner: owner.clone(),
                    tree: tree.clone(),
                    lock: lock.clone(),
                    link,
                    staged: file,
                    target: match link {
                        Link::Backlink => reverse.record_gitdir.clone(),
                        Link::Pointer => forward.tree_git_file.clone(),
                    },
                    before: pair.clone(),
                })
            };
            require_current(&pair)?;
            if rewrite_back {
                pair.backlink = replace_link(
                    &record,
                    RECORD_GITDIR_FILE_NAME,
                    &reverse.record_gitdir,
                    |file| authorize(&pair, Link::Backlink, file),
                    || require_current(&pair),
                )?;
                pair.back = reverse.record_gitdir.as_bytes().to_vec();
            }
            if rewrite_pointer {
                return replace_link(
                    &tree,
                    GIT_ENTRY_NAME,
                    &forward.tree_git_file,
                    |file| authorize(&pair, Link::Pointer, file),
                    || require_current(&pair),
                )
                .map(Some);
            }
            require_current(&pair)?;
            Ok(recovered)
        })
        .await
    }
}

fn replace_link(
    folder: &Path,
    name: &str,
    contents: &str,
    authorize: impl FnOnce(FileFacts) -> io::Result<()>,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<FileFacts> {
    let mut written = None;
    let published = replace_regular_file_while(
        folder,
        Path::new(name),
        ReplacementMode::Create(0o644),
        |file| {
            file.write_all(contents.as_bytes())?;
            // Pin the last write time before taking the stamp. A filesystem
            // can otherwise defer the implicit timestamp until close.
            file.set_modified(std::time::SystemTime::now())?;
            let staged = file_facts_of(file)?;
            written = Some(staged.identity);
            authorize(staged)
        },
        || check().map(|()| RegularFileChange::Replace),
    )?;
    let (facts, actual) = read_link(folder, name)?;
    if !published || written != Some(facts.identity) || actual != contents.as_bytes() {
        return Err(changed());
    }
    Ok(facts)
}
