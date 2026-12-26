//! Git decides the effective configuration, attributes and binary
//! classification. A fork writes only over the exact checkout bytes.

use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::repo::git_reads::GitObjectId;
use sidekicks_platforms::PathRules;

use super::{AttachedMountRow, ForkRestore, MadeTree};
use crate::git::index_objects::read_stage_entry;
use crate::git::process::version::GitFeature;
use crate::git::process::{CONFIG_UNSET_EXIT_CODE, GitCall, GitRunner, in_folder};
use crate::git::turn_snapshot::capture::{
    join_nul_terminated_listing, split_nul_terminated_listing_bytes,
};
use crate::git::turn_snapshot::command_capture::TreeEntry;
use crate::git::turn_snapshot::command_capture::evidence::{conversions, crlf_bytes};
use crate::git::turn_snapshot::refs::USE_REPLACE_REFS_PIN;
use crate::wsl::{distribution_place, entry_kind, join};

// Only Git interprets attribute precedence. Both observations must
// establish the same raw bytes before we can replace a tracked file.
#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(super) enum Conversion {
    None,
    Automatic,
    CrLf,
}

pub(super) struct Blob {
    digest: String,
    crlf: Option<String>,
    binary: bool,
}

impl Blob {
    pub(super) fn measure(digest: String, bytes: &[u8]) -> Self {
        Self {
            digest,
            crlf: crlf_bytes(bytes)
                .map(|converted| base16ct::lower::encode_string(&Sha256::digest(&converted))),
            binary: bytes.contains(&0),
        }
    }

    pub(super) fn checkout_digest(
        &self,
        (before, now): (Conversion, Conversion),
        automatic: Option<bool>,
    ) -> Option<&str> {
        let Some(crlf) = self.crlf.as_deref() else {
            return Some(&self.digest);
        };
        let convert = |action| match action {
            Conversion::None => Some(false),
            Conversion::Automatic if self.binary => Some(false),
            Conversion::Automatic => automatic,
            Conversion::CrLf => Some(true),
        };
        let expected = convert(before)?;
        (expected == convert(now)?).then_some(if expected { crlf } else { &self.digest })
    }
}

pub(super) fn attributes_call<'a>(
    root: &Path,
    head: &str,
    pinned: bool,
    paths: impl Iterator<Item = &'a str>,
) -> GitCall {
    let mut args = USE_REPLACE_REFS_PIN.to_vec();
    args.extend(["check-attr", "--all", "-z", "--stdin"]);
    if !pinned {
        args.push("--cached");
    }
    GitCall::read(in_folder(root, &args))
        .with_environment("GIT_ALLOW_PROTOCOL", "")
        .with_environment("GIT_ATTR_SOURCE", head)
        .with_input(join_nul_terminated_listing(paths))
}

/// Omit equal blobs only when the checkout rules preserve their bytes.
/// On a branch-dependent checkout the answer must wait for the fork.
pub(in crate::git) async fn unconverted_paths(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    head: &str,
    names: Vec<String>,
) -> io::Result<HashSet<String>> {
    if names.is_empty() {
        return Ok(HashSet::new());
    }
    let defaults = LineEndings::read(git, place, root).await?;
    if defaults.conditional || defaults.action(b"") != Some(Conversion::None) {
        return Ok(HashSet::new());
    }
    let actions = checkout_actions(git, place, root, head, names, defaults).await?;
    Ok(actions
        .into_iter()
        .filter_map(|(path, action)| (action == Conversion::None).then_some(path))
        .collect())
}

/// A conditional include may apply only in the new Git directory or
/// on the new branch. Ask Git there before setup when checkout could
/// not have run a hook that changed those inputs.
pub(super) enum CheckoutRules {
    Known(HashMap<String, Conversion>),
    InFork(Vec<String>),
}

impl CheckoutRules {
    pub(super) async fn before_add(
        git: &GitRunner,
        mount: &AttachedMountRow,
        head: &str,
        paths: Vec<String>,
    ) -> Self {
        if paths.is_empty() {
            return Self::Known(HashMap::new());
        }
        let root = Path::new(mount.canonical_root.as_str());
        let place = mount.place.as_ref();
        let read = async {
            let defaults = LineEndings::read(git, place, root).await?;
            if defaults.conditional {
                defaults.require_no_hooks(git, mount).await?;
                return Ok::<_, io::Error>(Self::InFork(paths));
            }
            Ok(Self::Known(
                checkout_actions(git, place, root, head, paths, defaults).await?,
            ))
        }
        .await;
        read.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not establish the fork's checkout conversions");
            Self::Known(HashMap::new())
        })
    }

    pub(super) async fn before_setup(
        self,
        git: &GitRunner,
        mount: &AttachedMountRow,
        tree: &MadeTree,
    ) -> HashMap<String, Conversion> {
        let paths = match self {
            Self::Known(verified) => return verified,
            Self::InFork(paths) => paths,
        };
        let place = mount.place.as_ref();
        let root = &tree.name.folder_path;
        let read = async {
            tree.require_current(git, mount)
                .await
                .map_err(io::Error::other)?;
            let defaults = LineEndings::read(git, place, root).await?;
            defaults.require_no_hooks(git, mount).await?;
            checkout_actions(git, place, root, tree.base.commit.as_str(), paths, defaults).await
        }
        .await;
        read.unwrap_or_else(|error| {
            tracing::warn!(%error, "could not verify the new branch's checkout conversions");
            HashMap::new()
        })
    }
}

async fn checkout_actions(
    git: &GitRunner,
    place: Option<&Place>,
    root: &Path,
    head: &str,
    paths: Vec<String>,
    defaults: LineEndings,
) -> io::Result<HashMap<String, Conversion>> {
    let pinned = git
        .version(place, GitFeature::AttributeSource)
        .await
        .map_err(io::Error::other)?
        .has(GitFeature::AttributeSource);
    let call = attributes_call(root, head, pinned, paths.iter().map(String::as_str));
    let reply = git.run(place, call).await.map_err(io::Error::other)?;
    if !reply.stderr.is_empty() {
        return Ok(HashMap::new());
    }
    let mut unproved = HashSet::new();
    let mut eol = HashSet::new();
    conversions(&reply.stdout, |path, key, _| {
        let name = std::str::from_utf8(path)
            .map_err(io::Error::other)?
            .to_owned();
        if pinned && matches!(key, b"text" | b"eol" | b"crlf") {
            eol.insert(name);
        } else {
            unproved.insert(name);
        }
        Ok(())
    })?;
    if !pinned {
        // Older Git reads the mounted index. Its attribute sources must
        // agree with the fork base before we can trust even an empty answer.
        let mut args = USE_REPLACE_REFS_PIN.to_vec();
        args.extend([
            "diff",
            "--cached",
            "--no-ext-diff",
            "--no-textconv",
            "--no-renames",
            "--name-only",
            "-z",
            head,
            "--",
            ":(glob)**/.gitattributes",
        ]);
        let diff = git
            .run(
                place,
                GitCall::read(in_folder(root, &args)).with_environment("GIT_ALLOW_PROTOCOL", ""),
            )
            .await
            .map_err(io::Error::other)?;
        if !diff.stderr.is_empty() || (!diff.stdout.is_empty() && !diff.stdout.ends_with(&[0])) {
            return Ok(HashMap::new());
        }
        for path in split_nul_terminated_listing_bytes(&diff.stdout) {
            let prefix = path
                .strip_suffix(b".gitattributes")
                .ok_or(io::ErrorKind::InvalidData)?;
            unproved.extend(
                paths
                    .iter()
                    .filter(|name| name.as_bytes().starts_with(prefix))
                    .cloned(),
            );
        }
    }
    let default = defaults
        .action(b"")
        .expect("no attribute uses the configured default");
    let mut result: HashMap<_, _> = paths
        .into_iter()
        .filter(|name| !unproved.contains(name) && !eol.contains(name))
        .map(|name| (name, default))
        .collect();
    // check-attr prints the same value for -text and text=unset. Ask Git
    // for its resolved action only for names that need this distinction.
    // --with-tree includes paths missing from the mounted index. No object
    // or mode from that index participates in the proof.
    eol.retain(|name| !unproved.contains(name));
    let mut names = eol.iter().peekable();
    while names.peek().is_some() {
        let mut args = USE_REPLACE_REFS_PIN.to_vec();
        args.extend([
            "--literal-pathspecs",
            "ls-files",
            "-z",
            "--full-name",
            "--format=%(eolattr)%x09%(path)",
            "--with-tree",
            head,
            "--",
        ]);
        extend_names(&mut args, &mut names);
        let call = GitCall::read(in_folder(root, &args))
            .with_environment("GIT_ALLOW_PROTOCOL", "")
            .with_environment("GIT_ATTR_SOURCE", head);
        let output = git.run(place, call).await.map_err(io::Error::other)?;
        if !output.stderr.is_empty() || !output.stdout.ends_with(&[0]) {
            continue;
        }
        for row in split_nul_terminated_listing_bytes(&output.stdout) {
            let (action, name) = split_action(row)?;
            if let Ok(name) = std::str::from_utf8(name)
                && eol.contains(name)
                && let Some(mode) = defaults.action(action)
            {
                result.insert(name.to_owned(), mode);
            }
        }
    }
    Ok(result)
}

// Leave room for quoting, transport and Git's other arguments on Windows.
fn extend_names<'a>(
    args: &mut Vec<&'a str>,
    names: &mut std::iter::Peekable<impl Iterator<Item = &'a String>>,
) {
    let mut size = 0;
    while let Some(name) = names.next_if(|name| size == 0 || size + name.len() < 8192) {
        size += name.len() + 1;
        args.push(name);
    }
}

pub(super) fn split_action(row: &[u8]) -> io::Result<(&[u8], &[u8])> {
    let tab = row
        .iter()
        .position(|&b| b == b'\t')
        .ok_or(io::ErrorKind::InvalidData)?;
    Ok((&row[..tab], &row[tab + 1..]))
}

// Only the defaults are outside Git's eolattr field. An omitted text
// attribute uses autocrlf alone. Explicit text also consults core.eol.
pub(super) struct LineEndings {
    auto_crlf: Option<bool>,
    native_crlf: bool,
    conditional: bool,
    custom_hooks: bool,
}

impl LineEndings {
    // Worktree add can run hooks in both the original and new Git
    // contexts. A custom hook directory is not ours to traverse.
    async fn require_no_hooks(&self, git: &GitRunner, mount: &AttachedMountRow) -> io::Result<()> {
        let place = mount.place.as_ref();
        let common = mount.common.as_deref().ok_or(io::ErrorKind::InvalidData)?;
        let hooks = join(place, common, "hooks");
        if self.custom_hooks {
            return Err(io::ErrorKind::Unsupported.into());
        }
        for name in [
            "reference-transaction",
            "post-index-change",
            "post-checkout",
        ] {
            if entry_kind(git, place, &join(place, &hooks, name))
                .await?
                .is_some()
            {
                return Err(io::ErrorKind::Unsupported.into());
            }
        }
        Ok(())
    }

    pub(super) async fn read(
        git: &GitRunner,
        place: Option<&Place>,
        root: &Path,
    ) -> io::Result<Self> {
        let call = GitCall::read(in_folder(
            root,
            &[
                "config",
                "--includes",
                "-z",
                "--type=bool-or-str",
                "--get-regexp",
                "^(core[.](autocrlf|eol|hookspath)|extensions[.]worktreeconfig|includeif[.].*[.]path)$",
            ],
        ));
        let native = distribution_place(place).is_none()
            && PathRules::NATIVE.has_carriage_return_line_ends();
        let mut settings = Self {
            auto_crlf: None,
            native_crlf: native,
            conditional: false,
            custom_hooks: false,
        };
        let output = match git.run(place, call).await {
            Ok(output) if output.stderr.is_empty() && output.stdout.ends_with(&[0]) => output,
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(error) if error.exit_code() == Some(CONFIG_UNSET_EXIT_CODE) => return Ok(settings),
            Err(error) => return Err(io::Error::other(error)),
        };
        for row in split_nul_terminated_listing_bytes(&output.stdout) {
            match row.to_ascii_lowercase().as_slice() {
                b"core.autocrlf\ntrue" => settings.auto_crlf = Some(true),
                b"core.autocrlf\ninput" => settings.auto_crlf = Some(false),
                b"core.autocrlf\nfalse" => settings.auto_crlf = None,
                b"core.eol\nlf" => settings.native_crlf = false,
                b"core.eol\ncrlf" => settings.native_crlf = true,
                b"core.eol\nnative" => settings.native_crlf = native,
                name if name.starts_with(b"core.hookspath\n") => settings.custom_hooks = true,
                // The not-yet-created checkout's Git directory and branch
                // can select configuration unseen in the source checkout.
                b"extensions.worktreeconfig\ntrue" => settings.conditional = true,
                b"extensions.worktreeconfig\nfalse" => {}
                name if name.starts_with(b"includeif.gitdir")
                    || name.starts_with(b"includeif.onbranch:") =>
                {
                    settings.conditional = true
                }
                name if name.starts_with(b"includeif.") => {}
                _ => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        Ok(settings)
    }

    pub(super) fn action(&self, eol: &[u8]) -> Option<Conversion> {
        Some(match eol {
            b"-text" | b"text eol=lf" | b"text=auto eol=lf" => Conversion::None,
            b"" if self.auto_crlf == Some(true) => Conversion::Automatic,
            b"" => Conversion::None,
            b"text" | b"text=auto" if !self.auto_crlf.unwrap_or(self.native_crlf) => {
                Conversion::None
            }
            b"text=auto" | b"text=auto eol=crlf" => Conversion::Automatic,
            b"text" | b"text eol=crlf" => Conversion::CrLf,
            _ => return None,
        })
    }
}

impl ForkRestore {
    // Git's automatic conversion also depends on its own binary and
    // mixed-ending classification. Read only bounded objects for requested
    // paths, once per unique blob. Recheck the id on the same index row.
    pub(super) async fn automatic_endings(
        &self,
        git: &GitRunner,
        tracked: &HashMap<PathBuf, TreeEntry>,
        digests: &HashMap<GitObjectId, Blob>,
        conversions: &HashMap<PathBuf, (Conversion, Conversion)>,
    ) -> io::Result<HashMap<GitObjectId, bool>> {
        let mut requested = HashMap::new();
        for (path, entry) in tracked {
            if let Some(&(before, now)) = conversions.get(path)
                && [before, now].contains(&Conversion::Automatic)
                && let Some(blob) = digests.get(&entry.object)
                && blob.crlf.is_some()
                && !blob.binary
            {
                requested
                    .entry(entry.object.clone())
                    .or_insert_with(|| PathRules::NATIVE.posix_form(path));
            }
        }
        let mut result = HashMap::new();
        if requested.is_empty()
            || !git
                .version(None, GitFeature::AttributeSource)
                .await
                .map_err(io::Error::other)?
                .has(GitFeature::AttributeSource)
        {
            return Ok(result);
        }
        let mut names = requested.values().peekable();
        while names.peek().is_some() {
            let mut args = USE_REPLACE_REFS_PIN.to_vec();
            args.extend([
                "--literal-pathspecs",
                "ls-files",
                "-z",
                "--full-name",
                "--format=%(eolinfo:index)%x09%(objectmode) %(objectname) %(stage)%x09%(path)",
                "--",
            ]);
            extend_names(&mut args, &mut names);
            let call = GitCall::read(in_folder(self.folder(), &args))
                .with_environment("GIT_ALLOW_PROTOCOL", "");
            let output = git.run(None, call).await.map_err(io::Error::other)?;
            if !output.stderr.is_empty() || !output.stdout.ends_with(&[0]) {
                continue;
            }
            for row in split_nul_terminated_listing_bytes(&output.stdout) {
                let (info, stage) = split_action(row)?;
                let entry = read_stage_entry(stage).ok_or(io::ErrorKind::InvalidData)?;
                if entry.stage == 0
                    && requested
                        .get(&entry.object)
                        .is_some_and(|name| name.as_bytes() == entry.path)
                    && matches!(info, b"lf" | b"crlf" | b"-text" | b"mixed" | b"none")
                {
                    result.insert(entry.object, info == b"lf");
                }
            }
        }
        Ok(result)
    }
}
