//! Git's two linking files. A move may repair one verified pair. A repository-wide
//! repair would also rewrite personal checkouts and unrelated stale records.

use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use sidekicks_contracts::place::Place;
use sidekicks_platforms::{
    EntryIdentity, FileFacts, PathRules, RegularFileChange, ReplacementMode, entry_identity,
    file_facts_of, open_file_identity, path_from_program_output, real_path, relative_path,
    replace_regular_file_while, resolve_path_against,
};
use sidekicks_std::file::bounded_read::read_within_ceiling;
use sidekicks_std::file::real_location::resolve_real_path;
use sidekicks_std::missing_entry::MissingEntry as _;

use super::ownership::{
    RegisteredWorktree, RegistrationRead, TreeRegistration, changed, open_link, sample_pair,
};
use super::publication::{IssuedPointer, Permit, Publication, Staged, publish};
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
    pub(crate) fn new(tree: &str, record: &str, relative: bool) -> Self {
        if relative {
            Self {
                tree_git_file: format!(
                    "gitdir: {}\n",
                    relative_path(PathRules::NATIVE, record, tree),
                ),
                record_gitdir: format!(
                    "{}/{GIT_ENTRY_NAME}\n",
                    relative_path(PathRules::NATIVE, tree, record),
                ),
            }
        } else {
            Self {
                tree_git_file: format!("gitdir: {record}\n"),
                record_gitdir: format!("{}\n", Path::new(tree).join(GIT_ENTRY_NAME).display()),
            }
        }
    }
}

// Read the contents and both stamps from the same open regular file.
fn read_link(folder: &Path, name: &str) -> io::Result<(FileFacts, Vec<u8>)> {
    let (file, facts) = open_link(folder, name)?.ok_or_else(changed)?;
    let contents = pointer_bytes(&file)?;
    if file_facts_of(&file)? != facts
        || entry_identity(&folder.join(name))?.identity != facts.identity
    {
        return Err(changed());
    }
    Ok((facts, contents))
}

/// Replaces the landed checkout's pointer only while its folder, pointer
/// and bytes still match. Blocks and fails on replacement or write failure.
pub(crate) fn relink_checkout(
    folder: &Path,
    expected: EntryIdentity,
    contents: &str,
) -> io::Result<()> {
    let check = || {
        if entry_identity(folder)?.identity != expected {
            return Err(changed());
        }
        read_link(folder, GIT_ENTRY_NAME)
    };
    let original = check()?;
    replace_link(folder, GIT_ENTRY_NAME, contents, None, || {
        if check()? != original {
            return Err(changed());
        }
        Ok(())
    })?;
    Ok(())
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

fn require_lock(record: &Path, reason: &str) -> io::Result<()> {
    let (_, locked) = read_link(record, RECORD_LOCK_FILE_NAME)?;
    if locked.strip_suffix(b"\n").unwrap_or(&locked) != reason.as_bytes() {
        return Err(changed());
    }
    Ok(())
}

fn pointer_target(tree: &Path, contents: &[u8]) -> io::Result<PathBuf> {
    let named = parse_git_file(Path::new(GIT_ENTRY_NAME), contents)?.ok_or_else(changed)?;
    resolve_path_against(
        tree.to_str().ok_or_else(changed)?,
        named.to_str().ok_or_else(changed)?,
    )
    .map(PathBuf::from)
}

impl IssuedPointer {
    /// A return to the original repository can leave a relative backlink
    /// resolved against the abandoned destination. Restore only that exact
    /// link, while the original pointer is still intact. A retry seeing a
    /// reciprocal pair does no write. Fails on other changes or read errors.
    pub(crate) async fn restore_backlink(
        &self,
        git: &GitRunner,
        place: Option<&Place>,
        common: &Path,
        lock: Option<String>,
    ) -> io::Result<()> {
        if let Some(distribution) = distribution_place(place) {
            let task = Task::RestoreBacklink(common.into(), Box::new(self.clone()), lock);
            return copies::request(git, distribution, task).await;
        }
        let record = self.owner.record_path(common)?;
        let issued = self.clone();
        tokio::task::spawn_blocking(move || {
            let tree = issued.tree();
            let pair = Pair::read(tree, &record)?;
            let require = || pair.require(&issued.owner, tree, &record, lock.as_deref());
            require()?;
            let pointer = tree.join(GIT_ENTRY_NAME);
            if pair.pointer != issued.before.pointer
                || pair.named != issued.before.named
                || pair.pointer.identity == issued.staged.identity
                || !components_equal(&pointer_target(tree, &pair.named)?, &record)
            {
                return Err(changed());
            }
            if parse_gitdir(&record, &pair.back)?
                .is_some_and(|path| components_equal(&path, &pointer))
            {
                return Ok(());
            }
            let intended = pointer_target(tree, issued.target.as_bytes())?;
            let target = crate::git::worktree::reads::common_folder_of_record(&intended)
                .ok_or_else(changed)?;
            if !pair.same_backlink(&issued.before)
                || !components_equal(&issued.owner.record_path(target)?, &intended)
                || parse_gitdir(&intended, &pair.back)?
                    .is_none_or(|path| !components_equal(&path, &pointer))
            {
                return Err(changed());
            }
            let links = LinkingFiles::new(
                tree.to_str().ok_or_else(changed)?,
                record.to_str().ok_or_else(changed)?,
                true,
            );
            replace_link(
                &record,
                RECORD_GITDIR_FILE_NAME,
                &links.record_gitdir,
                None,
                require,
            )?;
            Ok(())
        })
        .await
        .map_err(io::Error::other)?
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
#[derive(serde::Serialize, serde::Deserialize)]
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
        mut row: Publication<'_>,
    ) -> io::Result<Option<FileFacts>> {
        if let Some(distribution) = distribution_place(place) {
            let prior = row.prior.clone().map(Box::new);
            let task = Task::MoveRepository(Box::new(self), prior);
            return row.exchange(git, distribution, task).await;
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
        if permit
            .prior()
            .is_some_and(|prior| prior.tree() != tree || !prior.belongs_to(&owner.registration))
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
        owner
            .repair_links(&old, &tree, &common, Some(permit), lock)
            .await
    }
}

impl RegisteredWorktree {
    /// Repairs a pair after a checkout or its repository moved. Verifies the
    /// original destinations before replacing a link, including on retry.
    /// Fails on ambiguous names, changed identities or a write failure.
    pub(super) async fn repair_links(
        &self,
        old: &Path,
        new: &Path,
        common: &Path,
        permit: Option<Permit<'_, '_>>,
        lock: Option<String>,
    ) -> io::Result<Option<FileFacts>> {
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
        let rewrite_back = parse_gitdir(&record, back)?
            .is_none_or(|path| !components_equal(&path, &tree.join(GIT_ENTRY_NAME)));
        if !rewrite_pointer && !rewrite_back {
            if let Some(issued) = permit.as_ref().and_then(Permit::prior) {
                if !issued.staged_matches(pair.pointer)
                    || issued.target.as_bytes() != pair.named
                    || !issued.before.same_backlink(&pair)
                {
                    return Err(changed());
                }
                let renewed = self.registration.issued(pair.pointer);
                return read_within_ceiling(&tree, move |tree| {
                    pair.require(&renewed, tree, &record, lock.as_deref())?;
                    Ok(Some(pair.pointer))
                })
                .await;
            }
            return Ok(None);
        }
        if (rewrite_pointer && !points_to(old, &prior)?)
            || (rewrite_back
                && parse_gitdir(&prior, back)?
                    .is_none_or(|path| !components_equal(&path, &old.join(GIT_ENTRY_NAME))))
        {
            return Err(changed());
        }
        let tree_text = tree.to_str().ok_or_else(changed)?;
        let record_text = record.to_str().ok_or_else(changed)?;
        let forward = LinkingFiles::new(tree_text, record_text, relative);
        let relative_back = !path_from_program_output(back.trim_ascii().to_vec())?.has_root();
        let reverse = LinkingFiles::new(tree_text, record_text, relative_back);
        let owner = self.registration.clone();
        let permit = permit.filter(|_| rewrite_pointer && owner.needs_handle());
        publish(permit, move |staged| {
            pair.require(&owner, &tree, &record, lock.as_deref())?;
            // Write the backlink first. A stop leaves the original checkout
            // proof valid until the final pointer is published.
            if rewrite_back {
                pair.backlink = replace_link(
                    &record,
                    RECORD_GITDIR_FILE_NAME,
                    &reverse.record_gitdir,
                    None,
                    || pair.require(&owner, &tree, &record, lock.as_deref()),
                )?;
                pair.back = reverse.record_gitdir.into_bytes();
            }
            if rewrite_pointer {
                return replace_link(
                    &tree,
                    GIT_ENTRY_NAME,
                    &forward.tree_git_file,
                    staged.map(|file| (file, &owner, &pair)),
                    || pair.require(&owner, &tree, &record, lock.as_deref()),
                )
                .map(Some);
            }
            Ok(None)
        })
        .await
    }
}

fn replace_link(
    folder: &Path,
    name: &str,
    contents: &str,
    issue: Option<(Staged, &TreeRegistration, &Pair)>,
    check: impl FnOnce() -> io::Result<()>,
) -> io::Result<FileFacts> {
    let mut written = None;
    let published = replace_regular_file_while(
        folder,
        Path::new(name),
        ReplacementMode::Create(0o644),
        |file| {
            file.write_all(contents.as_bytes())?;
            written = Some(open_file_identity(file)?);
            if let Some((staged, owner, before)) = issue {
                staged.authorize(owner, folder, file_facts_of(file)?, contents, before)?;
            }
            Ok(())
        },
        || check().map(|()| RegularFileChange::Replace),
    )?;
    let (facts, actual) = read_link(folder, name)?;
    if !published || written != Some(facts.identity) || actual != contents.as_bytes() {
        return Err(changed());
    }
    Ok(facts)
}
