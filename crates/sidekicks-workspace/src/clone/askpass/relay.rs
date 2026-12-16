//! The distribution runs its own askpass program and private listener. The same private
//! stream carries an owner's environment, then one question and answer at a time.

use std::io;

use serde::{Deserialize, Serialize};
use sidekicks_contracts::place::WslPlace;
use sidekicks_contracts::project::ProjectId;
use sidekicks_contracts::repo::clone::AskpassAnswer;
use sidekicks_platforms::create_private_folder;
use sidekicks_platforms::wsl::{self, WslStream};
use sidekicks_store::data_folder::program_link_folder;
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use super::broker::{AskpassBroker, AskpassQuestion};
use super::program::git_askpass_program_path;
use crate::clone::card::CloneCards;
use crate::git::process::{GitCall, GitRunner};
use crate::wsl::{Request, Work};

#[derive(Serialize, Deserialize)]
enum Prompt {
    Ask { prompt: String, is_masked: bool },
    Withdrawn,
}

/// Bind a temporary listener to one Linux Git invocation. Releasing the stream ends its owner.
pub(crate) async fn serve(git: &GitRunner, mut stream: WslStream) -> io::Result<()> {
    let links = program_link_folder(&wsl::guest_folders(git.spawner())?.data);
    let folder = tempfile::tempdir()?;
    create_private_folder(folder.path())?;
    let broker = AskpassBroker::start(folder.path(), git_askpass_program_path(&links))
        .map_err(io::Error::other)?;
    let (outlet, mut questions) = mpsc::channel(1);
    let owner = broker
        .register(move |question| {
            let outlet = outlet.clone();
            async move {
                let (answer, reading) = oneshot::channel();
                outlet.send((question, answer)).await.ok()?;
                reading.await.ok().flatten()
            }
        })
        .map_err(io::Error::other)?;
    let environment = owner
        .environment()
        .map(|(name, value)| (name, value.to_string_lossy()));
    stream.reply(&environment).await?;
    loop {
        let (question, answer) = tokio::select! {
            read = stream.read_reply::<()>() => {
                match read {
                    Err(error) if error.kind()==io::ErrorKind::UnexpectedEof => break,
                    Err(error) => return Err(error),
                    Ok(()) => break,
                }
            }
            next = questions.recv() => {
                let Some(next) = next else {break};
                next
            }
        };
        if question.cancel.is_cancelled() {
            continue;
        }
        stream
            .reply(&Prompt::Ask {
                prompt: question.prompt,
                is_masked: question.is_masked,
            })
            .await?;
        let result = tokio::select! {
            reply = stream.read_reply::<Option<AskpassAnswer>>() => reply?,
            () = question.cancel.cancelled() => {
                // Drain a racing answer before asking again. It belongs only to this prompt.
                stream.reply(&Prompt::Withdrawn).await?;
                stream.read_reply::<Option<AskpassAnswer>>().await?
            }
        };
        drop(answer.send(result));
    }
    drop(owner);
    broker.close().await.map_err(io::Error::other)
}

/// Supplies only the environment of the distribution's own broker.
pub(crate) async fn open(
    git: &GitRunner,
    place: &WslPlace,
    call: GitCall,
) -> io::Result<(GitCall, WslStream)> {
    let mut stream = wsl::open(git.spawner(), place, &Request(Work::Askpass)).await?;
    let environment: Vec<(String, String)> = stream.read_reply().await?;
    let call = environment
        .into_iter()
        .fold(call, |call, (key, value)| call.with_environment(key, value));
    Ok((call, stream))
}

/// Runs alongside progress until Git exits. Closing a prompt takes it off the clone card.
pub(crate) async fn follow(
    mut stream: WslStream,
    cards: &CloneCards,
    project_id: ProjectId,
) -> io::Result<()> {
    loop {
        let Prompt::Ask { prompt, is_masked } = stream.read_reply::<Prompt>().await? else {
            continue;
        };
        let cancel = CancellationToken::new();
        let ask = cards.ask(
            project_id,
            AskpassQuestion {
                prompt,
                is_masked,
                cancel: cancel.clone(),
            },
        );
        tokio::pin!(ask);
        let answer = tokio::select! {
            answer = &mut ask => answer,
            withdrawn = stream.read_reply::<Prompt>() => {
                if !matches!(withdrawn?,Prompt::Withdrawn) {
                    return Err(io::Error::new(io::ErrorKind::InvalidData,"overlapping Git prompts"));
                }
                cancel.cancel();
                ask.await
            }
        };
        stream.reply(&answer).await?;
    }
}
