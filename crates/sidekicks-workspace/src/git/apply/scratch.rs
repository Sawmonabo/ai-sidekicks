//! Run Git against an unregistered private tree and index. Even checking a three-way
//! patch can materialize missing files and write objects, and a merge can run rerere.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_platforms::{
    NULL_DEVICE_PATH, PathRules, check_private_run_folder, create_private_folder,
};
use tempfile::TempDir;

use super::index::seed;
use super::publication::{Publication, originals};
use super::{PatchChange, PatchError};
use crate::git::cat_file::{ObjectAnswer, ObjectType, object_lines, read_batch_check_answers};
use crate::git::is_checkout_path;
use crate::git::process::{CONFIG_UNSET_EXIT_CODE, GitCall, GitError, GitRunner, in_folder};
use crate::git::turn_snapshot::capture::{
    LARGE_FILE_BYTES, ObjectFormat, join_nul_terminated_listing, split_nul_terminated_listing_bytes,
};
use crate::git::turn_snapshot::capture_folder::{OBJECTS_SEGMENT, quote_alternate};
use crate::git::turn_snapshot::command_capture::evidence::attributes;
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;
use crate::git::turn_snapshot::source::CheckoutSource;
use crate::git::worktree::reads::unquote_git_text;

struct Scratch<'a> {
    git: &'a GitRunner,
    folder: TempDir,
    tree: PathBuf,
    settings: Vec<OsString>,
    alternate: PathBuf,
    diff: Vec<u8>,
}

pub(super) async fn merge(
    git: &GitRunner,
    source: &CheckoutSource,
    diff: Vec<u8>,
) -> Result<(Publication, Vec<PatchChange>, BTreeSet<FilesystemPath>), PatchError> {
    let common = source.common().ok_or(PatchError::Path)?;
    let root = &source.checkout_root;
    let format = git
        .run(
            None,
            GitCall::read(in_folder(root, &["rev-parse", "--show-object-format"])),
        )
        .await?;
    let format = ObjectFormat::from_show_object_format(&format.stdout).map_err(io::Error::other)?;
    let settings = project_settings(git, root).await?;
    let folder = tokio::task::spawn_blocking(move || {
        let folder = tempfile::tempdir()?;
        create_private_folder(folder.path())?;
        std::fs::create_dir(folder.path().join("tree"))?;
        check_private_run_folder(folder.path()).map_err(io::Error::other)?;
        Ok::<_, io::Error>(folder)
    })
    .await
    .map_err(io::Error::other)??;
    let tree = folder.path().join("tree");
    let init = GitCall::read([
        OsString::from("init"),
        "--quiet".into(),
        "--template=".into(),
        format!("--object-format={}", format.name()).into(),
        tree.as_os_str().into(),
    ]);
    git.run(None, isolated(init)).await?;
    let scratch = Scratch {
        git,
        tree,
        folder,
        settings,
        alternate: quote_alternate(&common.join(OBJECTS_SEGMENT))?,
        diff,
    };
    let records = scratch.names().await?;
    let mut targets = BTreeSet::new();
    let mut skipped = BTreeSet::new();
    // Git can encode a type change or delete-then-rename as multiple
    // records. Its path selector cannot separate them.
    for name in &records {
        if !targets.insert(name.clone()) {
            skipped.insert(name.clone());
        }
    }
    let sources = sources(&scratch.diff, &records, &targets, &mut skipped)?;
    targets.retain(|name| !skipped.contains(name));
    let selected = |targets: &BTreeSet<FilesystemPath>| {
        targets
            .iter()
            .chain(targets.iter().filter_map(|target| sources.get(target)))
            .cloned()
            .collect::<BTreeSet<_>>()
    };
    let names = selected(&targets);
    let distinct: BTreeSet<_> = names
        .iter()
        .map(|name| PathRules::NATIVE.comparable_components(Path::new(name.as_str())))
        .collect();
    if names.len() != distinct.len() {
        return Err(PatchError::Path);
    }
    let seed = seed(git, source, &names).await?;
    scratch
        .run(
            &["update-index", "-z", "--index-info"],
            Vec::new(),
            seed.listing,
        )
        .await?;
    let tree = scratch.run(&["write-tree"], Vec::new(), Vec::new()).await?;
    let tree = std::str::from_utf8(&tree).map_err(io::Error::other)?.trim();
    let before = seed.index;
    let mut protected = scratch.unsupported(root, &names).await?;
    let tracked: Vec<_> = before
        .merged
        .iter()
        .filter(|(name, entry)| names.contains(*name) && entry.is_regular_file())
        .collect();
    if !tracked.is_empty() {
        let ids = tracked
            .iter()
            .map(|(_, entry)| &entry.object)
            .collect::<Vec<_>>();
        let sizes = scratch
            .run(
                &["cat-file", "--batch-check"],
                Vec::new(),
                object_lines(ids.iter().copied()),
            )
            .await?;
        let sizes = read_batch_check_answers(&sizes, &ids).map_err(io::Error::other)?;
        for ((name, _), size) in tracked.iter().copied().zip(sizes) {
            if !matches!(size, ObjectAnswer::Found { object_type: ObjectType::Blob, size } if size <= LARGE_FILE_BYTES)
            {
                protected.insert(name.clone());
            }
        }
    }
    let input = join_nul_terminated_listing(
        tracked
            .into_iter()
            .filter(|(name, _)| !protected.contains(*name))
            .map(|(name, _)| name.as_str()),
    );
    if !input.is_empty() {
        // Git produces the project's working bytes, and refreshes the private
        // cache so --3way checks the scratch files without consulting live files.
        scratch
            .run(
                &["checkout-index", "-u", "-z", "--stdin"],
                Vec::new(),
                input,
            )
            .await?;
    }
    let admitted = names.difference(&protected).cloned().collect();
    let originals = originals(
        source.clone(),
        scratch.tree.clone(),
        admitted,
        before.clone(),
    )
    .await?;
    let mut after = before;
    after.conflicts.clear();
    targets.retain(|target| {
        let keep = originals.contains_key(target)
            && sources
                .get(target)
                .is_none_or(|from| originals.get(from).is_some_and(|file| file.is_some()));
        if !keep {
            skipped.insert(target.clone());
        }
        keep
    });
    if targets.is_empty() {
        return Err(PatchError::Rejected(
            "The patch has no changes to apply.".to_owned(),
        ));
    }
    let mut retried = false;
    // A three-way failure may mean a completed conflict. Only retry in the
    // private tree if Git has made no changes at all.
    let paths = loop {
        let failure = match scratch.apply(false, None, &skipped).await {
            Ok(_) => None,
            Err(GitError::Exited {
                code: Some(1),
                stderr,
                ..
            }) => Some(stderr),
            Err(error) => return Err(error.into()),
        };
        let output = scratch
            .run(
                &[
                    "diff-index",
                    "--cached",
                    "--raw",
                    "--no-abbrev",
                    "--no-renames",
                    "--no-ext-diff",
                    "--no-textconv",
                    "-z",
                    tree,
                    "--",
                ],
                Vec::new(),
                Vec::new(),
            )
            .await?;
        // An excluded record must not change even a staged entry that
        // appeared in the original listing.
        let paths = selected(&targets);
        after.changes(&output, &paths)?;
        let Some(stderr) = failure else {
            break paths;
        };
        if !after.conflicts.is_empty() {
            break paths;
        }
        if !output.is_empty() || retried {
            return Err(PatchError::Rejected(stderr));
        }
        retried = true;
        let mut checked = BTreeSet::new();
        for target in targets {
            match scratch.apply(true, Some(&target), &skipped).await {
                Ok(_) => {
                    checked.insert(target);
                }
                Err(GitError::Exited { code: Some(1), .. }) => {
                    skipped.insert(target);
                }
                Err(error) => return Err(error.into()),
            }
        }
        if checked.is_empty() {
            return Err(PatchError::Rejected(stderr));
        }
        targets = checked;
    };
    // The patch itself may have introduced conversion rules or a merge driver.
    if scratch.settings != project_settings(git, root).await? {
        return Err(PatchError::Rejected(
            "The project's Git settings changed.".to_owned(),
        ));
    }
    let changed = scratch.unsupported(root, &paths).await?;
    targets.retain(|target| {
        let keep = !changed.contains(target)
            && sources
                .get(target)
                .is_none_or(|from| !changed.contains(from));
        if !keep {
            skipped.insert(target.clone());
        }
        keep
    });
    let publication = Publication {
        source: source.clone(),
        folder: scratch.folder,
        index: seed.live,
        originals,
        sources,
    };
    let (publication, changes, skipped) =
        tokio::task::spawn_blocking(move || publication.plan(targets, skipped, after))
            .await
            .map_err(io::Error::other)??;
    if changes.is_empty() {
        return Err(PatchError::Rejected(
            "The patch has no changes to apply.".to_owned(),
        ));
    }
    Ok((publication, changes, skipped))
}

// No external filters, merge drivers, templates or live rerere state enter
// the private repository. Only Git's built-in conversion rules may run.
fn isolated(call: GitCall) -> GitCall {
    call.with_environment("GIT_CONFIG_NOSYSTEM", "1")
        .with_environment("GIT_CONFIG_GLOBAL", NULL_DEVICE_PATH)
        .with_environment("GIT_ATTR_NOSYSTEM", "1")
}

async fn project_settings(git: &GitRunner, root: &Path) -> Result<Vec<OsString>, PatchError> {
    let mut settings = vec![
        OsString::from("-c"),
        format!("core.attributesFile={NULL_DEVICE_PATH}").into(),
    ];
    let config = GitCall::read(in_folder(
        root,
        &[
            "config",
            "--includes",
            "-z",
            "--get-regexp",
            "^(core[.](autocrlf|eol|safecrlf|filemode)|merge[.](conflictstyle|default))$",
        ],
    ));
    let reply = match git.run(None, config).await {
        Ok(reply) => reply,
        Err(error) if error.exit_code() == Some(CONFIG_UNSET_EXIT_CODE) => return Ok(settings),
        Err(error) => return Err(error.into()),
    };
    for row in split_nul_terminated_listing_bytes(&reply.stdout) {
        let text = std::str::from_utf8(row).map_err(io::Error::other)?;
        let (key, value) = text.split_once('\n').unwrap_or((text, "true"));
        if key == "merge.default" {
            if !matches!(value, "text" | "binary" | "union") {
                return Err(PatchError::Rejected(
                    "The project uses a custom merge driver.".to_owned(),
                ));
            }
        } else if !matches!(
            key,
            "core.autocrlf"
                | "core.eol"
                | "core.safecrlf"
                | "core.filemode"
                | "merge.conflictstyle"
        ) {
            return Err(PatchError::Path);
        }
        settings.extend([OsString::from("-c"), format!("{key}={value}").into()]);
    }
    Ok(settings)
}

impl Scratch<'_> {
    // The private index provides tracked .gitattributes. Do not silently
    // substitute it for any other rules affecting the live checkout.
    async fn unsupported(
        &self,
        root: &Path,
        names: &BTreeSet<FilesystemPath>,
    ) -> Result<BTreeSet<FilesystemPath>, PatchError> {
        let input = join_nul_terminated_listing(names.iter().map(|path| path.as_str()));
        let live = self
            .git
            .run(
                None,
                GitCall::read(in_folder(root, &["check-attr", "-z", "--stdin", "--all"]))
                    .with_environment("GIT_ALLOW_PROTOCOL", "")
                    .with_input(input.clone()),
            )
            .await?;
        let attrs = self
            .run(
                &["check-attr", "--cached", "-z", "--stdin", "--all"],
                Vec::new(),
                input,
            )
            .await?;
        if !live.stderr.is_empty() {
            return Err(PatchError::Rejected(
                "The project’s file attributes could not be checked.".to_owned(),
            ));
        }
        let mut protected = BTreeSet::new();
        let mut rules = BTreeMap::new();
        attributes(&live.stdout, |path, key, value| {
            let key = (path.to_vec(), key.to_vec());
            rules.insert(key, value.to_vec());
            Ok(())
        })?;
        attributes(&attrs, |path, key, value| {
            if rules.remove(&(path.to_vec(), key.to_vec())).as_deref() != Some(value)
                || key == b"filter"
                || (key == b"merge"
                    && !matches!(value, b"text" | b"binary" | b"union" | b"set" | b"unset"))
            {
                let name = std::str::from_utf8(path).map_err(io::Error::other)?;
                protected.insert(FilesystemPath::new(name.to_owned()).map_err(io::Error::other)?);
            }
            Ok(())
        })?;
        for (path, _) in rules.into_keys() {
            protected.insert(FilesystemPath::new(
                String::from_utf8(path).map_err(io::Error::other)?,
            )?);
        }
        Ok(protected)
    }

    async fn run(
        &self,
        command: &[&str],
        more: Vec<OsString>,
        input: Vec<u8>,
    ) -> Result<Vec<u8>, GitError> {
        let mut args = in_folder(&self.tree, &USE_REPLACE_REFS_PIN);
        args.extend(
            [
                "--literal-pathspecs",
                "-c",
                "rerere.enabled=false",
                "-c",
                "core.splitIndex=false",
            ]
            .map(OsString::from),
        );
        args.extend(self.settings.iter().cloned());
        args.extend(command.iter().map(OsString::from));
        args.extend(more);
        let call = isolated(GitCall::read(args))
            .with_environment("GIT_INDEX_FILE", self.folder.path().join("index"))
            .with_environment("GIT_ALTERNATE_OBJECT_DIRECTORIES", &self.alternate)
            .with_environment("GIT_ALLOW_PROTOCOL", "")
            .with_input(input);
        Ok(self.git.run(None, call).await?.stdout)
    }

    async fn names(&self) -> Result<Vec<FilesystemPath>, PatchError> {
        let options = ["apply", "--numstat", "-z"];
        let stats = self.run(&options, Vec::new(), self.diff.clone()).await?;
        let records = stats.strip_suffix(&[0]).ok_or(PatchError::Path)?;
        let mut names = Vec::new();
        for entry in records.split(|&byte| byte == 0) {
            let path = entry
                .splitn(3, |&byte| byte == b'\t')
                .nth(2)
                .ok_or(PatchError::Path)?;
            names.push(path_name(path)?);
        }
        Ok(names)
    }

    async fn apply(
        &self,
        check: bool,
        include: Option<&FilesystemPath>,
        skipped: &BTreeSet<FilesystemPath>,
    ) -> Result<Vec<u8>, GitError> {
        let mut options = vec!["apply", "--3way"];
        if check {
            options.push("--check");
        }
        let paths = if let Some(path) = include {
            vec![format!("--include={}", literal_pattern(path.as_str())).into()]
        } else {
            skipped
                .iter()
                .map(|path| OsString::from(format!("--exclude={}", literal_pattern(path.as_str()))))
                .collect()
        };
        self.run(&options, paths, self.diff.clone()).await
    }
}

fn path_name(bytes: &[u8]) -> Result<FilesystemPath, PatchError> {
    let name = std::str::from_utf8(bytes).map_err(io::Error::other)?;
    if !is_checkout_path(Path::new(name))
        || name.split('/').any(|part| part.is_empty() || part == ".")
    {
        return Err(PatchError::Path);
    }
    Ok(FilesystemPath::new(name.to_owned())?)
}

// A Git patch can change names using --- and +++ even without an
// extended rename header. Bind both to the corresponding numstat record.
// Traditional unified diffs use one name chosen by Git for both sides.
fn sources(
    diff: &[u8],
    records: &[FilesystemPath],
    targets: &BTreeSet<FilesystemPath>,
    skipped: &mut BTreeSet<FilesystemPath>,
) -> Result<BTreeMap<FilesystemPath, FilesystemPath>, PatchError> {
    let mut destinations = records.iter();
    let mut pairs = BTreeMap::new();
    let mut lines = diff.split(|&byte| byte == b'\n').peekable();
    let mut git = false;
    while let Some(line) = lines.next() {
        if !line.starts_with(b"diff --git ") {
            continue;
        }
        git = true;
        let target = destinations.next().ok_or(PatchError::Path)?;
        let mut from = None;
        let mut to = None;
        let mut old = None;
        let mut new = None;
        let mut added = false;
        let mut deleted = false;
        while let Some(&line) = lines.peek() {
            if line.starts_with(b"diff --git ")
                || line.starts_with(b"@@")
                || line == b"GIT binary patch"
            {
                break;
            }
            let _ = lines.next();
            if line.starts_with(b"new file mode ") {
                added = true;
            } else if line.starts_with(b"deleted file mode ") {
                deleted = true;
            } else if let Some(raw) = line
                .strip_prefix(b"rename from ")
                .or_else(|| line.strip_prefix(b"rename old "))
                .or_else(|| line.strip_prefix(b"copy from "))
            {
                if from.replace(header_name(raw, false)?).is_some() {
                    return Err(PatchError::Path);
                }
            } else if let Some(raw) = line
                .strip_prefix(b"rename to ")
                .or_else(|| line.strip_prefix(b"rename new "))
                .or_else(|| line.strip_prefix(b"copy to "))
            {
                if to.replace(header_name(raw, false)?).is_some() {
                    return Err(PatchError::Path);
                }
            } else if let Some(raw) = line.strip_prefix(b"--- ") {
                if !added && old.replace(header_name(raw, true)?).is_some() {
                    return Err(PatchError::Path);
                }
            } else if let Some(raw) = line.strip_prefix(b"+++ ")
                && !deleted
                && new.replace(header_name(raw, true)?).is_some()
            {
                return Err(PatchError::Path);
            }
        }
        if from.is_some() != to.is_some()
            || to.as_ref().is_some_and(|name| name != target)
            || new.as_ref().is_some_and(|name| name != target)
            || old
                .as_ref()
                .is_some_and(|name| name != from.as_ref().unwrap_or(target))
            || from.as_ref() == Some(target)
        {
            skipped.insert(target.clone());
        }
        if let Some(from) = from {
            if skipped.contains(target) {
                if targets.contains(&from) {
                    skipped.insert(from);
                }
            } else {
                pairs.insert(target.clone(), from);
            }
        }
    }
    if git && destinations.next().is_some() {
        return Err(PatchError::Path);
    }
    Ok(pairs)
}

// The two hunk paths have one Git prefix and an optional tab-separated
// timestamp. Extended copy and rename names have neither.
fn header_name(raw: &[u8], prefixed: bool) -> Result<FilesystemPath, PatchError> {
    let raw = raw
        .split(|&byte| byte == b'\r' || (prefixed && byte == b'\t'))
        .next()
        .ok_or(PatchError::Path)?;
    if raw.starts_with(b"\"") {
        // Git ends a C-quoted path at the first unescaped closing quote.
        // Never let extra text name a different source.
        let mut escaped = false;
        let end = raw[1..].iter().position(|&byte| {
            if escaped {
                escaped = false;
                return false;
            }
            if byte == b'\\' {
                escaped = true;
            }
            byte == b'"'
        });
        if end.map(|at| at + 2) != Some(raw.len()) {
            return Err(PatchError::Path);
        }
    }
    let text = unquote_git_text(raw).ok_or(PatchError::Path)?;
    if prefixed {
        let slash = text
            .iter()
            .position(|&byte| byte == b'/')
            .ok_or(PatchError::Path)?;
        path_name(&text[slash + 1..])
    } else {
        path_name(&text)
    }
}

// apply's include/exclude use wildmatch even when pathspecs are literal.
fn literal_pattern(path: &str) -> String {
    let mut pattern = String::with_capacity(path.len());
    for character in path.chars() {
        if matches!(character, '*' | '?' | '[' | '\\') {
            pattern.push('\\');
        }
        pattern.push(character);
    }
    pattern
}
