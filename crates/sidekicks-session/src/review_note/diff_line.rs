//! Resolve a review note only in the comparison that supplied it. Reuse the checkout's patch
//! reader for both sides, including renames, plain captures and guest paths. A line outside the
//! hunks uses the same checked post-image as expanded context in Review.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::PathBuf;

use diffy::Line;
use diffy::patch_set::PatchSetParseError;
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{ReviewNoteComparison, ReviewNoteScope, ReviewNoteSide};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_workspace::git::diff::branch::merge_base;
use sidekicks_workspace::git::diff::document::{note_excerpt, read_note_gaps};
use sidekicks_workspace::git::diff::editor::offer_paths;
use sidekicks_workspace::git::diff::working::{PlainCapture, read_changes};
use sidekicks_workspace::git::diff::{
    DiffError, FilePatch, has_commit, hunk_lines, read_patches, text_sections,
};
use sidekicks_workspace::git::process::{GitError, GitRunner};

/// The members of a note that name its line in its comparison.
#[derive(Clone, Copy, Debug)]
pub(crate) struct NoteLocation<'a> {
    /// The comparison the note was left in.
    pub(crate) comparison: &'a ReviewNoteComparison,
    /// The file.
    pub(crate) path: &'a FilesystemPath,
    /// The original path, present only on a rename.
    pub(crate) old_path: Option<&'a FilesystemPath>,
    /// The line's side.
    pub(crate) side: ReviewNoteSide,
    /// The line, or the last of several.
    pub(crate) line: SafeInt<1>,
}

/// Why a noted line could not be read.
#[derive(Debug, thiserror::Error)]
pub enum NotedLineError {
    /// The comparison or its checked file could not be read.
    #[error(transparent)]
    Comparison(#[from] DiffError),
    /// A patch reader stopped before it returned its quotes.
    #[error("the patch reader stopped")]
    Reader(#[from] tokio::task::JoinError),
    /// Git's diff of the noted file did not parse.
    #[error("git's diff of the noted file could not be read")]
    Patch(#[source] PatchSetParseError),
}

struct Comparison {
    base: GitObjectId,
    head: Option<GitObjectId>,
    files: Vec<FilePatch>,
}

/// One read of a session's notes shares a patch set across all notes on the same pair.
pub(crate) struct NotedLineReader {
    git: GitRunner,
    place: Option<Place>,
    folder: PathBuf,
    plain: Option<(PathBuf, PlainCapture)>,
}

impl NotedLineReader {
    /// A reader of notes' lines in `folder`, a project at `place`, read through `git`.
    pub(crate) fn new(git: GitRunner, place: Option<Place>, folder: PathBuf) -> Self {
        Self {
            git,
            place,
            folder,
            plain: None,
        }
    }

    /// Read a plain project against its session start, never a repository in a parent folder.
    pub(crate) fn use_plain_capture(&mut self, data_folder: PathBuf, capture: PlainCapture) {
        self.plain = Some((data_folder, capture));
    }

    async fn has_commits(&self, base: &GitObjectId, head: &GitObjectId) -> Result<bool, DiffError> {
        let place = self.place.as_ref();
        Ok(self.plain.is_none()
            && has_commit(&self.git, place, &self.folder, base).await?
            && has_commit(&self.git, place, &self.folder, head).await?)
    }

    /// A new publication compares the host's current branch tips at their fork. Missing
    /// history leaves removed notes held. Other Git errors prevent checking the request.
    pub(super) async fn request_base(
        &self,
        base: &GitObjectId,
        head: &GitObjectId,
    ) -> Result<Option<GitObjectId>, NotedLineError> {
        if !self.has_commits(base, head).await? {
            return Ok(None);
        }
        match merge_base(
            &self.git,
            self.place.as_ref(),
            &self.folder,
            base.as_str(),
            head.as_str(),
        )
        .await
        {
            Ok(commit) => Ok(Some(commit)),
            Err(DiffError::Git(GitError::Exited { code: Some(1), .. })) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    async fn comparison(&self, comparison: &ReviewNoteComparison) -> Result<Comparison, DiffError> {
        let place = self.place.as_ref();
        match comparison {
            ReviewNoteComparison::WorkingTree(_) => {
                let plain = self.plain.as_ref().map(|(data, capture)| {
                    (
                        data.as_path(),
                        PlainCapture {
                            session_id: capture.session_id,
                            lineage_id: capture.lineage_id,
                        },
                    )
                });
                let changes = read_changes(&self.git, place, &self.folder, plain).await?;
                Ok(Comparison {
                    base: changes.base_commit_id,
                    head: None,
                    files: changes.files,
                })
            }
            ReviewNoteComparison::Committed(note) => {
                let base = &note.base;
                let head = &note.head_commit_id;
                let files = if self.has_commits(base, head).await? {
                    read_patches(&self.git, place, &self.folder, base.as_str(), head.as_str())
                        .await?
                } else {
                    Vec::new()
                };
                Ok(Comparison {
                    base: base.clone(),
                    head: Some(head.clone()),
                    files,
                })
            }
        }
    }

    /// Resolve a batch in input order. A missing comparison only strands its own notes.
    /// File failures leave other paths and the session's pending reviews available.
    pub(crate) async fn read(&self, locations: &[NoteLocation<'_>]) -> Vec<Option<String>> {
        let mut result = vec![None; locations.len()];
        let mut pairs = HashMap::<_, Vec<usize>>::new();
        for (index, location) in locations.iter().enumerate() {
            let pair = match location.comparison {
                ReviewNoteComparison::WorkingTree(_) => None,
                ReviewNoteComparison::Committed(note) => Some((&note.base, &note.head_commit_id)),
            };
            pairs.entry(pair).or_default().push(index);
        }
        for group in pairs.into_values() {
            let Comparison { base, head, files } =
                match self.comparison(locations[group[0]].comparison).await {
                    Ok(comparison) => comparison,
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "the comparison for held review notes is unavailable"
                        );
                        continue;
                    }
                };
            let mut requested = HashMap::<_, Vec<usize>>::new();
            for index in group {
                requested
                    .entry(locations[index].path.as_str())
                    .or_default()
                    .push(index);
            }
            for file in files {
                let Some(mut indices) = requested.remove(file.path.as_str()) else {
                    continue;
                };
                if file.binary || file.is_unreadable() || file.patch.is_empty() {
                    continue;
                }
                indices.retain(|&index| {
                    let location = &locations[index];
                    if file.old_path.as_deref() != location.old_path.map(FilesystemPath::as_str) {
                        return false;
                    }
                    match location.comparison {
                        ReviewNoteComparison::WorkingTree(note) => {
                            note.scope == ReviewNoteScope::Changes
                                && note.base == base
                                && file.matches_working_blob(note.working_tree_blob_id.as_ref())
                        }
                        ReviewNoteComparison::Committed(_) => true,
                    }
                });
                if indices.is_empty() {
                    continue;
                }
                let lines = indices
                    .iter()
                    .map(|&index| (locations[index].side, locations[index].line))
                    .collect();
                match self.read_file(file, head.as_ref(), lines).await {
                    Ok(quotes) => {
                        for (index, quote) in indices.into_iter().zip(quotes) {
                            result[index] = quote;
                        }
                    }
                    Err(error) => tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the reviewed file is unavailable"
                    ),
                }
            }
        }
        result
    }

    async fn read_file(
        &self,
        mut file: FilePatch,
        head: Option<&GitObjectId>,
        lines: Vec<Coordinate>,
    ) -> Result<Vec<Option<String>>, NotedLineError> {
        let bytes = file.patch.bytes().await?;
        let (mut quotes, gaps) =
            tokio::task::spawn_blocking(move || lines_of_change(&bytes, &lines)).await??;
        if gaps.is_empty() {
            return Ok(quotes);
        }
        let place = self.place.as_ref();
        if head.is_none()
            && let Err(error) = offer_paths(
                &self.git,
                place,
                &self.folder,
                std::slice::from_mut(&mut file),
            )
            .await
        {
            tracing::warn!(
                error = &error as &(dyn Error + 'static),
                "the working file for expanded review lines is unavailable"
            );
            return Ok(quotes);
        }
        let numbers: Vec<_> = gaps.keys().copied().collect();
        match read_note_gaps(&self.git, place, &self.folder, &file, head, &numbers).await {
            Ok(excerpts) => {
                for (number, excerpt) in numbers.into_iter().zip(excerpts) {
                    for &index in &gaps[&number] {
                        quotes[index].clone_from(&excerpt);
                    }
                }
            }
            Err(error) => {
                tracing::warn!(
                    error = &error as &(dyn Error + 'static),
                    "the expanded lines for held review notes are unavailable"
                )
            }
        }
        Ok(quotes)
    }
}

type Coordinate = (ReviewNoteSide, SafeInt<1>);
type Gaps = HashMap<SafeInt<1>, Vec<usize>>;

// Scan the file once, keeping only the requested quotes. Translate old-side context to the
// post-image using the line counts through the last preceding hunk.
fn lines_of_change(
    patch: &[u8],
    lines: &[Coordinate],
) -> Result<(Vec<Option<String>>, Gaps), NotedLineError> {
    let requested: HashSet<_> = lines
        .iter()
        .filter_map(|&(side, line)| {
            usize::try_from(line.get())
                .ok()
                .map(|number| (side, number))
        })
        .collect();
    let mut found = HashMap::new();
    let mut ends = Vec::new();
    for text in text_sections(patch).map_err(NotedLineError::Patch)? {
        for hunk in text.hunks() {
            let old_range = hunk_lines(hunk.old_range());
            let new_range = hunk_lines(hunk.new_range());
            let mut old = old_range.start;
            let mut new = new_range.start;
            for line in hunk.lines() {
                let mut take = |side, counter: &mut usize, text: &[u8]| {
                    let key = (side, *counter);
                    if requested.contains(&key) {
                        let body = text
                            .strip_suffix(b"\r\n")
                            .or_else(|| text.strip_suffix(b"\n"))
                            .unwrap_or(text);
                        found.insert(key, note_excerpt(&String::from_utf8_lossy(body)));
                    }
                    *counter += 1;
                };
                match line {
                    Line::Context(text) => {
                        take(ReviewNoteSide::Added, &mut new, text);
                        take(ReviewNoteSide::Removed, &mut old, text);
                    }
                    Line::Insert(text) => take(ReviewNoteSide::Added, &mut new, text),
                    Line::Delete(text) => take(ReviewNoteSide::Removed, &mut old, text),
                }
            }
            ends.push((old_range.end, new_range.end));
        }
    }
    let mut quotes = vec![None; lines.len()];
    let mut gaps = Gaps::new();
    if !ends.is_empty() {
        for (index, &(side, line)) in lines.iter().enumerate() {
            let Ok(number) = usize::try_from(line.get()) else {
                continue;
            };
            if let Some(text) = found.get(&(side, number)) {
                quotes[index] = Some(text.clone());
                continue;
            }
            let preceding = ends.partition_point(|&(old, _)| old <= number);
            let head_line = if side == ReviewNoteSide::Removed && preceding > 0 {
                let (old, new) = ends[preceding - 1];
                new.checked_add(number - old)
                    .and_then(|value| u64::try_from(value).ok())
                    .and_then(SafeInt::new)
            } else {
                Some(line)
            };
            if let Some(line) = head_line {
                gaps.entry(line).or_default().push(index);
            }
        }
    }
    Ok((quotes, gaps))
}

#[cfg(test)]
mod tests {

    use sidekicks_contracts::free_form_string::FilesystemPath;
    use sidekicks_contracts::repo::git_reads::GitObjectId;
    use sidekicks_contracts::review_note::{
        ReviewNoteComparison, ReviewNoteScope, ReviewNoteSide, WorkingTreeReviewNoteComparison,
    };
    use sidekicks_contracts::wire::integer::SafeInt;
    use sidekicks_workspace::git::process::test_git_runner;
    use sidekicks_workspace::git::process::test_repository::git_in;

    use super::{NoteLocation, NotedLineReader};

    fn file_path(path: &str) -> FilesystemPath {
        FilesystemPath::new(path.to_owned()).expect("the path is a filesystem path")
    }

    // Fails when either side reads a file the note's path or earlier path leads to outside the
    // working folder, or when the containment check refuses a path inside it.
    #[tokio::test]
    async fn diff_line_refuses_a_path_outside_the_folder_on_both_sides() {
        let git = test_git_runner();
        // The repository holds the working folder, so `../` still names a file git can read.
        let repository = tempfile::tempdir().expect("the temporary folder is made");
        let folder = repository.path().join("folder");
        std::fs::create_dir_all(&folder).expect("the working folder is made");
        std::fs::write(repository.path().join("secret.txt"), "secret\n")
            .expect("the outside file is written");
        std::fs::write(folder.join("inside.txt"), "inside\n").expect("the inside file is written");
        git_in(&git, repository.path(), &["init"]).await;
        git_in(&git, repository.path(), &["add", "--all"]).await;
        git_in(
            &git,
            repository.path(),
            &[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgSign=false",
                "commit",
                "--message=first",
            ],
        )
        .await;
        // This fixture reviews a subfolder. Keep Git's patch paths relative to that folder.
        git_in(&git, &folder, &["config", "diff.relative", "true"]).await;
        std::fs::write(folder.join("inside.txt"), "inside\nchanged\n")
            .expect("the inside file is changed");
        let comparison = ReviewNoteComparison::WorkingTree(WorkingTreeReviewNoteComparison {
            scope: ReviewNoteScope::Changes,
            base: GitObjectId::new(git_in(&git, &folder, &["rev-parse", "HEAD"]).await)
                .expect("the comparison starts at the first commit"),
            working_tree_blob_id: Some(
                GitObjectId::new(git_in(&git, &folder, &["hash-object", "inside.txt"]).await)
                    .expect("the changed file has a blob id"),
            ),
            request_number: None,
        });
        let inside = file_path("inside.txt");
        let outside = file_path("../secret.txt");
        let reader = NotedLineReader::new(git, None, folder);

        let mut locations = Vec::new();
        for (side, path, old_path) in [
            (ReviewNoteSide::Added, &inside, None),
            (ReviewNoteSide::Removed, &inside, None),
            (ReviewNoteSide::Added, &outside, None),
            (ReviewNoteSide::Removed, &inside, Some(&outside)),
        ] {
            let location = NoteLocation {
                comparison: &comparison,
                path,
                old_path,
                side,
                line: SafeInt::<1>::new(1).expect("one is a line"),
            };
            locations.push(location);
        }

        assert_eq!(
            reader.read(&locations).await,
            [
                Some("inside".to_owned()),
                Some("inside".to_owned()),
                None,
                None
            ]
        );
    }
}
