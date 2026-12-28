//! A claimed answer cannot cross to a later input, even on the same document.

use sidekicks_artifact::ingest::service::temporary::SelectedAttachment;
use sidekicks_contracts::preview::screencast::{
    PreviewChosenFile, PreviewScreencastFileChooseRequest as Request,
    PreviewScreencastFileChooseResponse as Response,
};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_platforms::create_missing_private_folders;
use sidekicks_std::mutex_lock::lock;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::oneshot;

use super::{Mode, Question, Selection, clean_name, relative};
use crate::cdp::Result;
use crate::host::Browser;
use crate::page_link::PageLink;
use crate::pages::Refusal;
use crate::screencast::Viewer;

/// Single-use right to deliver a selection. A failure, including during resolution of
/// the original session's artifacts, releases the page's waiting picker as well.
pub struct Answer {
    question: Arc<Question>,
    reply: oneshot::Sender<Option<Selection>>,
    request: Request,
}

impl<L: PageLink + 'static> Browser<L> {
    /// Claim only a live question, before resolving or copying any file.
    pub async fn claim_chooser(&self, viewer: &Viewer, request: Request) -> Result<Answer> {
        let (question, reply) = self
            .with_viewer(
                viewer,
                &request.page_id,
                request.session_id,
                async |page, watching, _| {
                    let question = lock(&page.input_owner().files.pending)
                        .clone()
                        .ok_or(Refusal::NoPage)?;
                    question.check()?;
                    if question.device.message_id != request.message_id
                        || !question.device.watching.ptr_eq(&Arc::downgrade(&watching))
                    {
                        return Err(Refusal::NoPage.into());
                    }
                    let reply = lock(&question.reply).take().ok_or(Refusal::NoPage)?;
                    Ok((question, reply))
                },
            )
            .await?;
        Ok(Answer {
            question,
            reply,
            request,
        })
    }
}

impl Question {
    pub(super) fn check(&self) -> Result<()> {
        self.device.check()?;
        if self.canceled.is_cancelled() {
            return Err(Refusal::NoPage.into());
        }
        Ok(())
    }
}

impl Answer {
    /// The artifact ids to resolve against this exact session. Sign-ins use only local spools.
    pub fn request(&self) -> &Request {
        &self.request
    }

    /// Sources are the session resolver's stored paths and original leaf names in request order.
    /// No path outside those stored copies and this chooser's private spools comes from a peer.
    pub async fn set(self, mut sources: Vec<SelectedAttachment>) -> Result<Response> {
        let Self {
            question,
            reply,
            request,
        } = self;
        let count = request.files.len();
        let set = SafeInt::new(u64::try_from(count)?).ok_or(Refusal::FilePath)?;
        question.check()?;
        if count == 0 {
            reply.send(None).map_err(|_unsent| Refusal::NoPage)?;
            return Ok(Response { set });
        }
        let folder = question.mode == Mode::SelectFolder;
        if (question.mode == Mode::SelectSingle && count != 1)
            || folder != request.folder_name.is_some()
            || request.files.iter().any(|file| {
                file.path.is_some() != folder
                    || file
                        .path
                        .as_ref()
                        .is_some_and(|path| !relative(path.as_str()))
            })
        {
            return Err(Refusal::FilePath.into());
        }
        if request.session_id.is_none() {
            let uploads = question.uploads.lock().await;
            let uploads = uploads.as_ref().ok_or(Refusal::FilePath)?;
            for file in &request.files {
                let selected = uploads
                    .files
                    .file(file.artifact_id)
                    .ok_or(Refusal::FilePath)?;
                sources.push(selected);
            }
        }
        if sources.len() != count {
            return Err(Refusal::FilePath.into());
        }
        let (done, delivered) = oneshot::channel();
        let ready = tokio::task::spawn_blocking(move || {
            let mut selection = Selection {
                paths: Vec::new(),
                copies: Vec::new(),
                done,
            };
            if let Some(name) = request.folder_name {
                let scratch = question.area.scratch()?;
                let root = scratch.path.join(clean_name(name.as_str()));
                create_missing_private_folders(&root)?;
                selection.paths.push(root);
                selection.copies.push(scratch);
            }
            for (file, selected) in request.files.into_iter().zip(sources) {
                question.check()?;
                let source = selected.path();
                let expected = Some((&selected, &question.canceled));
                let origin = source.parent().ok_or(Refusal::FilePath)?;
                if folder {
                    let target = child(&selection.paths[0], &file)?;
                    create_missing_private_folders(target.parent().ok_or(Refusal::FilePath)?)?;
                    selection.copies[0].copy(origin, &source, &target, expected)?;
                } else {
                    let scratch = question.area.scratch()?;
                    let target = scratch.path.join(clean_name(selected.name()));
                    scratch.copy(origin, &source, &target, expected)?;
                    selection.paths.push(target);
                    selection.copies.push(scratch);
                }
            }
            question.check()?;
            Ok::<_, sidekicks_workflow::engine::ports::PortError>(selection)
        })
        .await??;
        reply.send(Some(ready)).map_err(|_unsent| Refusal::NoPage)?;
        delivered.await.map_err(|_closed| Refusal::NoPage)?;
        Ok(Response { set })
    }
}

fn child(root: &Path, file: &PreviewChosenFile) -> Result<PathBuf> {
    let relative = file.path.as_ref().ok_or(Refusal::FilePath)?;
    Ok(relative
        .as_str()
        .split('/')
        .map(clean_name)
        .fold(root.to_owned(), |path, leaf| path.join(leaf)))
}
