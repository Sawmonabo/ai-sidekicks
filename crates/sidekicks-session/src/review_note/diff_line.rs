//! Resolve a review note only in the comparison that supplied it. Reuse the checkout's patch
//! reader for both sides, including renames, plain captures and guest paths. A line outside the
//! hunks uses the same checked post-image as expanded context in Review.

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_contracts::review_note::{ReviewNoteComparison, ReviewNoteScope, ReviewNoteSide};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_workspace::git::diff::branch::merge_base;
use sidekicks_workspace::git::diff::catalog::stream_patches;
use sidekicks_workspace::git::diff::document::read_note_gaps;
use sidekicks_workspace::git::diff::editor::offer_paths;
use sidekicks_workspace::git::diff::working::{PlainCapture, stream_changes};
use sidekicks_workspace::git::diff::{DiffError, FilePatch, has_commit};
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
    ) -> Result<Option<GitObjectId>, DiffError> {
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
            Err(error) => Err(error),
        }
    }

    async fn comparison(
        &self,
        comparison: &ReviewNoteComparison,
        requested: &HashMap<&str, Vec<usize>>,
    ) -> Result<Comparison, DiffError> {
        let includes = |path: &str| requested.contains_key(path);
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
                let changes = stream_changes(&self.git, place, &self.folder, plain).await?;
                Ok(Comparison {
                    base: changes.base_commit_id,
                    head: None,
                    files: changes.files.noted_files(includes).await?,
                })
            }
            ReviewNoteComparison::Committed(note) => {
                let base = &note.base;
                let head = &note.head_commit_id;
                let files = if self.has_commits(base, head).await? {
                    stream_patches(&self.git, place, &self.folder, base.as_str(), head.as_str())
                        .await?
                        .noted_files(includes)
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
            let comparison = locations[group[0]].comparison;
            let mut requested = HashMap::<_, Vec<usize>>::new();
            for index in group {
                requested
                    .entry(locations[index].path.as_str())
                    .or_default()
                    .push(index);
            }
            let Comparison { base, head, files } =
                match self.comparison(comparison, &requested).await {
                    Ok(comparison) => comparison,
                    Err(error) => {
                        tracing::warn!(
                            error = &error as &(dyn Error + 'static),
                            "the comparison for held review notes is unavailable"
                        );
                        continue;
                    }
                };
            for file in files {
                let Some(indices) = requested.remove(file.path.as_str()) else {
                    continue;
                };
                let mut lines = HashMap::<_, Vec<usize>>::new();
                for index in indices {
                    let location = &locations[index];
                    if file.old_path.as_deref() != location.old_path.map(FilesystemPath::as_str) {
                        continue;
                    }
                    if let ReviewNoteComparison::WorkingTree(note) = location.comparison
                        && (note.scope != ReviewNoteScope::Changes
                            || note.base != base
                            || !file.matches_working_blob(note.working_tree_blob_id.as_ref()))
                    {
                        continue;
                    }
                    lines
                        .entry((location.side, location.line))
                        .or_default()
                        .push(index);
                }
                if let Err(error) = self
                    .read_file(file, head.as_ref(), lines, &mut result)
                    .await
                {
                    tracing::warn!(
                        error = &error as &(dyn Error + 'static),
                        "the reviewed file is unavailable"
                    );
                }
            }
        }
        result
    }

    async fn read_file(
        &self,
        mut file: FilePatch,
        head: Option<&GitObjectId>,
        lines: HashMap<(ReviewNoteSide, SafeInt<1>), Vec<usize>>,
        quotes: &mut [Option<String>],
    ) -> Result<(), DiffError> {
        // The patch supplies hunk quotes and translates either side of a gap to the
        // post-image. Only the checked file can supply the missing text.
        let mut found = Vec::new();
        let mut gaps = HashMap::<SafeInt<1>, Vec<usize>>::new();
        for ((side, line), indices) in lines {
            let Some(position) = file.patch.locate(side, line).await? else {
                continue;
            };
            if position.excerpt.is_some() {
                found.push((indices, position.excerpt));
            } else if let Some(number) = u64::try_from(position.new).ok().and_then(SafeInt::new) {
                gaps.entry(number).or_default().extend(indices);
            }
        }
        // A failed lookup must not publish a partial set based on hash iteration order.
        for (indices, quote) in found {
            for index in indices {
                quotes[index].clone_from(&quote);
            }
        }
        if gaps.is_empty() {
            return Ok(());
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
            return Ok(());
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
        Ok(())
    }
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
