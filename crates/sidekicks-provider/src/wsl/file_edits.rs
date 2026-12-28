//! Resolve paths and enumerate the files of one held operation on the executor's disk.
//! A guest walk uses one stream. Each side holds at most one entry and the active folders.

use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_platforms::{
    HeldFolder, PathRules, RegularFileOpen, Spawner, open_regular_file,
    wsl::{self, WslStream},
};
use sidekicks_std::file::real_location::resolve_real_location;
use sidekicks_workspace::git::is_checkout_path;
use sidekicks_workspace::git::turn_snapshot::source::CheckoutSource;

use super::Request;

#[derive(Serialize, Deserialize)]
enum Task {
    Resolve { path: PathBuf, follows: bool },
    Walk(Box<Tree>),
}

/// The filesystem that owns the executor's file handles.
pub struct FileEdits(Option<WslStream>);

/// A depth-first stream of entries, without following links in the original tree.
pub struct EditPaths(Walk);

enum Walk {
    Guest(WslStream),
    Native(Option<NativeWalk>),
}

/// A file about to be changed and, for a copy, the original file.
#[derive(Serialize, Deserialize)]
pub struct EditPath {
    /// Absolute destination, or the name being removed.
    pub path: PathBuf,
    /// The executor's source on the same disk.
    pub source: Option<PathBuf>,
}

impl FileEdits {
    /// Open one scoped stream, if the executor runs in a distribution.
    pub async fn open(spawner: &Spawner, place: Option<&WslPlace>) -> io::Result<Self> {
        Ok(Self(match place {
            Some(place) => Some(wsl::open(spawner, place, &Request::FileEdits).await?),
            None => None,
        }))
    }

    /// Follow the last link only for a request that follows it on the executor.
    pub async fn resolve(&mut self, path: &Path, follows: bool) -> io::Result<PathBuf> {
        match &mut self.0 {
            Some(stream) => {
                stream
                    .reply(&Task::Resolve {
                        path: path.into(),
                        follows,
                    })
                    .await?;
                stream.read_reply().await
            }
            None => resolve(path, follows).await,
        }
    }

    /// Walk a remove's own tree, or enumerate only a copy's source names.
    pub async fn paths(
        self,
        checkout: &CheckoutSource,
        root: &Path,
        destination: Option<&Path>,
        recursive: bool,
    ) -> io::Result<EditPaths> {
        let tree = Tree {
            checkout: checkout.clone(),
            root: root.into(),
            destination: destination.map(Path::to_owned),
            recursive,
        };
        Ok(EditPaths(match self.0 {
            Some(mut stream) => {
                stream.reply(&Task::Walk(Box::new(tree))).await?;
                Walk::Guest(stream)
            }
            None => Walk::Native(Some(NativeWalk::new(tree)?)),
        }))
    }
}

impl EditPaths {
    /// The next affected file, or the end of the entire walk.
    pub async fn next(&mut self) -> io::Result<Option<EditPath>> {
        match &mut self.0 {
            Walk::Guest(stream) => stream.read_reply().await,
            Walk::Native(walk) => next(walk).await,
        }
    }
}

pub(super) async fn serve(mut stream: WslStream) -> io::Result<()> {
    loop {
        match stream.read_reply().await {
            Ok(Task::Resolve { path, follows }) => {
                // Resolution may follow a dangling link chain. End it if
                // the requesting copy is canceled or reaches its deadline.
                let result = tokio::select! {
                    biased;
                    _ = stream.read_reply::<()>() => return Ok(()),
                    result = resolve(&path, follows) => result?,
                };
                stream.reply(&result).await?;
            }
            Ok(Task::Walk(tree)) => {
                let mut walk = Some(NativeWalk::new(*tree)?);
                let (mut reader, mut writer) = stream.split();
                return tokio::select! {
                    biased;
                    _ = reader.read_reply::<()>() => Ok(()),
                    finished = async {
                        while let Some(entry) = next(&mut walk).await? {
                            writer.reply(&Some(entry)).await?;
                        }
                        writer.reply(&None::<EditPath>).await
                    } => finished,
                };
            }
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Tree {
    checkout: CheckoutSource,
    root: PathBuf,
    destination: Option<PathBuf>,
    recursive: bool,
}

struct NativeWalk {
    tree: Tree,
    first: bool,
    folders: Vec<Folder>,
}

struct Folder {
    path: PathBuf,
    names: Box<dyn Iterator<Item = io::Result<OsString>> + Send>,
}

enum Step {
    Continue,
    Finished,
    Leaf(EditPath, bool),
}

impl NativeWalk {
    fn new(tree: Tree) -> io::Result<Self> {
        let execution = &tree.checkout.execution_root;
        let inside = |path: &Path| {
            path.is_absolute()
                && !path.components().any(|part| part == Component::ParentDir)
                && (path == execution || PathRules::NATIVE.is_within(execution, path))
        };
        if !execution.is_absolute()
            || !inside(&tree.root)
            || tree
                .destination
                .as_deref()
                .is_some_and(|path| !inside(path))
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        Ok(Self {
            tree,
            first: true,
            folders: Vec::new(),
        })
    }

    // One directory entry per blocking step. Cancellation never leaves a detached
    // walk running through an unbounded tree.
    fn step(&mut self) -> io::Result<Step> {
        let path = if std::mem::take(&mut self.first) {
            self.tree.root.clone()
        } else {
            let Some(folder) = self.folders.last_mut() else {
                return Ok(Step::Finished);
            };
            let Some(name) = folder.names.next().transpose()? else {
                self.folders.pop();
                return Ok(Step::Continue);
            };
            folder.path.join(name)
        };
        let source = &self.tree.checkout;
        source.require_original()?;
        let root = &source.checkout_root;
        let relative = path.strip_prefix(root).map_err(io::Error::other)?;
        if !relative.as_os_str().is_empty() && !is_checkout_path(relative) {
            return Ok(Step::Continue);
        }
        if let Some(folder) = HeldFolder::open_beneath(root, relative)? {
            if !self.tree.recursive {
                return Ok(Step::Finished);
            }
            if self
                .tree
                .destination
                .as_ref()
                .is_some_and(|to| to.starts_with(&self.tree.root))
            {
                return Ok(Step::Finished);
            }
            folder.require_named_entry(&path)?;
            source.require_original()?;
            self.folders.push(Folder {
                path,
                names: Box::new(folder.entry_names()?),
            });
            return Ok(Step::Continue);
        }
        let Some(destination) = &self.tree.destination else {
            return Ok(Step::Leaf(EditPath { path, source: None }, false));
        };
        // Copy follows an existing destination only for a regular source.
        let follows = match open_regular_file(root, relative)? {
            RegularFileOpen::Opened(_) => true,
            RegularFileOpen::Link => false,
            RegularFileOpen::SpecialFile => return Ok(Step::Continue),
            RegularFileOpen::Gone => return Err(io::ErrorKind::NotFound.into()),
        };
        let suffix = path
            .strip_prefix(&self.tree.root)
            .map_err(io::Error::other)?;
        let target = if suffix.as_os_str().is_empty() {
            destination.clone()
        } else {
            destination.join(suffix)
        };
        Ok(Step::Leaf(
            EditPath {
                path: target,
                source: Some(path),
            },
            follows,
        ))
    }
}

async fn next(walk: &mut Option<NativeWalk>) -> io::Result<Option<EditPath>> {
    loop {
        let Some(mut state) = walk.take() else {
            return Ok(None);
        };
        let (state, step) = tokio::task::spawn_blocking(move || {
            let step = state.step();
            (state, step)
        })
        .await
        .map_err(io::Error::other)?;
        match step? {
            Step::Finished => return Ok(None),
            Step::Continue => *walk = Some(state),
            Step::Leaf(mut leaf, follows) => {
                if leaf.source.is_some() {
                    leaf.path = resolve(&leaf.path, follows).await?;
                }
                *walk = Some(state);
                return Ok(Some(leaf));
            }
        }
    }
}

async fn resolve(path: &Path, follows: bool) -> io::Result<PathBuf> {
    if !path.is_absolute() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    if !follows && let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        return Ok(resolve_real_location(parent).await?.join(name));
    }
    let mut resolved = resolve_real_location(path).await?;
    // A write through a dangling link creates the missing target.
    while let Some(parent) = resolved.parent() {
        match tokio::fs::symlink_metadata(&resolved).await {
            Ok(metadata) if metadata.is_symlink() => {
                let target = tokio::fs::read_link(&resolved).await?;
                resolved = resolve_real_location(&parent.join(target)).await?;
            }
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(resolved)
}
