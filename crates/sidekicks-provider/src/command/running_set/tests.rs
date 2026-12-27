use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use futures::FutureExt as _;
use futures::future::BoxFuture;
use sidekicks_contracts::command::{
    AgentCommandEndedPayload, AgentCommandSubscribeFrame, CommandEnding, CommandId, ExitCode,
    RunningCommand,
};
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::driver::runtime_binding::RuntimeBindingId;
use sidekicks_contracts::provider::tool_call::ToolCallId;
use sidekicks_contracts::run::id::RunId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::integer::{SafeInt, SafeSignedInt};
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_ipc::registry::{HandlerError, TransportId};
use sidekicks_std::mutex_lock::lock;
use tokio::sync::mpsc;

use super::{
    CommandEndingAppender, CommandInput, PromptAnswer, RunningCommandSets, WrapperCommand,
    next_sent_frame, next_sent_set_where,
};
use crate::command::channel::stop::StoppedCommandParties;
use crate::command::channel::{PartyId, mint_party_id};
use crate::command::waiting_checks::WaitingState;
use crate::driver::capabilities::{
    DriverCapabilities, DriverCapabilityFlag, DriverCapabilityFlags,
};
use crate::driver::contract::MockProviderDriver;
use crate::driver::contract::error::DriverError;
use crate::driver::registry::ProviderRegistry;
use crate::driver::test_registry::{first_provider, registry_of_first_provider};
use crate::port::running_command_publisher::{
    CommandStart, CommandStopCause, ProviderCommandEnd, ProviderCommandOutcome, ReseedScope,
    RunningCommandPublisher as _, RunningCommandStart,
};

mod endings;

const SESSION: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0e";
const RUN: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0f";

/// An ending as appended: the binding it went on, its payload and its body.
type Appended = (RuntimeBindingId, AgentCommandEndedPayload, Option<String>);

/// Endings handed to the test as they are appended.
struct SentEndings(mpsc::UnboundedSender<Appended>);

/// What a scripted driver was asked, in order, and the refusal its next stop answers.
#[derive(Default)]
struct DriverScript {
    asked: Mutex<Vec<&'static str>>,
    stop_refusal: Mutex<Option<DriverError>>,
}

struct Fixture {
    sets: RunningCommandSets,
    endings: mpsc::UnboundedReceiver<Appended>,
}

impl CommandEndingAppender for SentEndings {
    fn append(
        &self,
        binding_id: RuntimeBindingId,
        ending: AgentCommandEndedPayload,
        summary: Option<String>,
    ) -> BoxFuture<'_, ()> {
        self.0
            .send((binding_id, ending, summary))
            .expect("the test reads every ending");
        async {}.boxed()
    }
}

impl DriverScript {
    fn note(&self, act: &'static str) {
        lock(&self.asked).push(act);
    }

    fn asked(&self) -> Vec<&'static str> {
        lock(&self.asked).clone()
    }
}

/// A driver whose command acts note themselves in `script`, its stop answering the refusal the
/// script holds and its move answering `moved`.
fn scripted_driver(script: &Arc<DriverScript>, moved: bool) -> ProviderRegistry {
    let mut driver = MockProviderDriver::new();
    let stopping = Arc::clone(script);
    driver.expect_stop_command().returning(move |_| {
        stopping.note("stop");
        let refusal = lock(&stopping.stop_refusal).take();
        // The provider answers after a turn of the runtime, so a second stop can come meanwhile.
        async move {
            tokio::task::yield_now().await;
            refusal.map_or(Ok(StoppedCommandParties::default()), Err)
        }
        .boxed()
    });
    let moving = Arc::clone(script);
    driver
        .expect_move_command_to_background()
        .returning(move |_| {
            moving.note("background");
            async move { Ok(moved) }.boxed()
        });
    let writing = Arc::clone(script);
    driver.expect_write_command_input().returning(move |_| {
        writing.note("write");
        async { Ok(()) }.boxed()
    });
    let providers = registry_of_first_provider(Arc::new(driver));
    providers
        .record_capabilities(
            &first_provider(),
            DriverCapabilities {
                flags: DriverCapabilityFlags::from_fn(|flag| {
                    flag == DriverCapabilityFlag::CommandBackground
                }),
                contract_version: sidekicks_contracts::wire::text::FreeFormText::new(
                    "1".to_owned(),
                )
                .expect("a version"),
            },
        )
        .expect("registered driver");
    providers
}

fn binding(id: &str) -> RuntimeBindingId {
    RuntimeBindingId::new(id.to_owned()).expect("a binding id")
}

fn fixture() -> Fixture {
    let (sender, endings) = mpsc::unbounded_channel();
    let sets = RunningCommandSets::new(
        Arc::new(|_session: &SessionId| Some(binding("binding-a"))),
        Arc::new(SentEndings(sender)),
    );
    Fixture { sets, endings }
}

fn session() -> SessionId {
    SessionId::new(SESSION).expect("a session id")
}

fn command(id: &str) -> CommandId {
    CommandId::new(id.to_owned()).expect("a command id")
}

fn exit_code(code: i64) -> Option<ExitCode> {
    SafeSignedInt::new(code)
}

fn running(fixture: &Fixture, id: &str) -> RunningCommandStart {
    fixture
        .sets
        .command_start(session(), &command(id))
        .expect("running")
}

/// A command `id` running `name`.
fn start(id: &str, name: &str) -> CommandStart {
    CommandStart {
        provider: first_provider(),
        session_id: session(),
        command_id: command(id),
        run_id: RunId::new(RUN).expect("a run id"),
        tool_call_id: None,
        binding_id: binding("binding-a"),
        name: NonEmptyText::new(name.to_owned()).expect("a name"),
        started_at: WireInstant::now(),
        line: Some(name.to_owned()),
        process_id: None,
        is_backgrounded: false,
        can_move_to_background: true,
        holds_output_while_waiting: false,
        accepts_input: false,
    }
}

async fn next_ending(fixture: &mut Fixture) -> Appended {
    tokio::time::timeout(Duration::from_secs(5), fixture.endings.recv())
        .await
        .expect("an ending comes")
        .expect("the endings stay open")
}

fn refusal_code(error: HandlerError) -> RefusalCode {
    match error {
        HandlerError::Refused(refusal) => refusal.code,
        other @ (HandlerError::Internal(_) | HandlerError::Canceled) => {
            panic!("not a refusal: {other}")
        }
    }
}

fn end(code: Option<i64>, summary: Option<&str>) -> ProviderCommandEnd {
    ProviderCommandEnd {
        exit_code: code.and_then(SafeSignedInt::new),
        summary: summary.map(str::to_owned),
        outcome: None,
        duration_ms: None,
    }
}

fn refused_stop(acts: &DriverScript) {
    *lock(&acts.stop_refusal) = Some(DriverError::from(DomainError::new(
        "gone",
        RefusalCode::ProviderUnavailable,
    )));
}

/// The row `id` in `set`.
fn row<'a>(set: &'a [RunningCommand], id: &str) -> &'a RunningCommand {
    set.iter()
        .find(|row| row.command_id == command(id))
        .expect("the row")
}

// Each cell of the running set's table. Fails when a cell's branch is changed: the person's stop
// not ending a command by the person, a summary kept on a finished ending or dropped from a failed
// one, a reseed that keeps an unlisted background row or ends a foreground one outside its scope,
// a move refused or allowed in the wrong state, a write taken by a command that takes no input,
// a refused stop that leaves the row stopping, a second stop answered before the first, a
// provider's own stop read by its exit code, a waiting reading dropped, a wrapper that starts
// before its row left unpaired, or a provider exit that drops the wrapper's code. Mutations:
// `facts.waiting = Some(state)` dropped; `unpaired.paired.send_replace(true)` dropped;
// a provider stop read as success; the `Stopping` arm of `stop` answering `Ok(())` at
// once.
#[tokio::test]
async fn each_cell_of_the_table_moves_a_row_as_its_event_says() {
    let mut fixture = fixture();
    let acts = Arc::new(DriverScript::default());
    let driver = scripted_driver(&acts, true);
    let mut feed = fixture.sets.subscribe(session());
    assert_eq!(next_sent_set_where(&mut feed, |_| true).await, Vec::new());

    // Absent: output is dropped, a stop answers at once, a move and a write are refused.
    fixture.sets.publish_output(
        &RunningCommandStart::from(&start("absent", "not running")),
        "lost".to_owned(),
    );
    fixture
        .sets
        .stop(
            &driver,
            &RunningCommandStart::from(&start("absent", "not running")),
            CommandStopCause::Person,
        )
        .await
        .expect("a command not running is stopped");
    let refused = fixture
        .sets
        .move_to_background(&driver, session(), &command("absent"))
        .await;
    assert_eq!(
        refusal_code(refused.expect_err("refused")),
        RefusalCode::AgentCommandNotInForeground
    );
    let input = CommandInput {
        device_id: DeviceId::new("device".to_owned()).expect("a device id"),
        transport_id: TransportId(1),
        text: Some("y".to_owned()),
        is_end_of_input: false,
    };
    let refused = fixture
        .sets
        .write(&driver, session(), &command("absent"), input.clone())
        .await;
    assert_eq!(
        refusal_code(refused.expect_err("refused")),
        RefusalCode::AgentCommandTakesNoInput
    );
    assert_eq!(acts.asked(), Vec::<&str>::new());

    // Start: added in the foreground; the same id again is ignored. A start in the background and
    // a move whose start was missed both add a background row.
    fixture.sets.command_started(start("stop-me", "sleep 1"));
    fixture.sets.command_started(start("stop-me", "sleep 2"));
    let set = next_sent_set_where(&mut feed, |_| true).await;
    assert_eq!(set.len(), 1);
    assert!(set[0].waiting_in_foreground && set[0].can_move_to_background);
    fixture
        .sets
        .command_moved_to_background(start("missed", "make"));
    let set = next_sent_set_where(&mut feed, |_| true).await;
    assert!(!set[1].waiting_in_foreground && !set[1].can_move_to_background);

    // Output of a held row is an output frame.
    fixture
        .sets
        .publish_output(&running(&fixture, "stop-me"), "tick".to_owned());
    assert_eq!(
        next_sent_frame(&mut feed).await,
        AgentCommandSubscribeFrame::Output {
            session_id: session(),
            command_id: command("stop-me"),
            end_offset: SafeInt::from_usize("tick".len()),
            full_output_available: true,
            data: "tick".to_owned(),
        }
    );

    // The person's stop on a running command is the provider's act, sent once: a second stop while
    // it is under way is answered as it is, and the provider's end then ends it by the person, no
    // summary kept. A row stopping is moved by no one.
    let stop_me = running(&fixture, "stop-me");
    let (first, second) = tokio::join!(
        fixture
            .sets
            .stop(&driver, &stop_me, CommandStopCause::Person),
        fixture
            .sets
            .stop(&driver, &stop_me, CommandStopCause::Person),
    );
    first.expect("stopped");
    second.expect("stopped again");
    assert_eq!(acts.asked(), ["stop"]);
    let refused = fixture
        .sets
        .move_to_background(&driver, session(), &command("stop-me"))
        .await;
    assert_eq!(
        refusal_code(refused.expect_err("refused")),
        RefusalCode::AgentCommandNotInForeground
    );
    fixture.sets.command_ended(
        &running(&fixture, "stop-me"),
        end(Some(143), Some("killed")),
    );
    let (_, ending, summary) = next_ending(&mut fixture).await;
    assert_eq!(
        (ending.command_id, ending.ending, summary),
        (command("stop-me"), CommandEnding::EndedByPerson, None)
    );

    // A refused stop refuses the stop that waited on it too, and puts the row back as it was.
    fixture.sets.command_started(start("refuse-stop", "top"));
    refused_stop(&acts);
    let refuse_stop = running(&fixture, "refuse-stop");
    let (first, second) = tokio::join!(
        fixture
            .sets
            .stop(&driver, &refuse_stop, CommandStopCause::Person),
        fixture
            .sets
            .stop(&driver, &refuse_stop, CommandStopCause::Person),
    );
    for refused in [first, second] {
        assert_eq!(
            refusal_code(refused.expect_err("refused")),
            RefusalCode::ProviderUnavailable
        );
    }
    let set = next_sent_set_where(&mut feed, |set| {
        set.iter()
            .any(|row| row.command_id == command("refuse-stop"))
    })
    .await;
    assert!(row(&set, "refuse-stop").can_move_to_background);
    fixture
        .sets
        .command_ended(&running(&fixture, "refuse-stop"), end(Some(0), None));
    let (_, ending, _) = next_ending(&mut fixture).await;
    assert_eq!(ending.ending, CommandEnding::Finished);

    // The provider's own end: exit 0 finishes with no summary; a provider's stop with its summary
    // fails with the summary as the body, even where its wrapper's command exited 0.
    fixture.sets.command_started(start("finish", "ls"));
    fixture
        .sets
        .command_ended(&running(&fixture, "finish"), end(Some(0), Some("ok")));
    let (_, ending, summary) = next_ending(&mut fixture).await;
    assert_eq!(
        (ending.ending, ending.exit_code, summary),
        (CommandEnding::Finished, exit_code(0), None)
    );
    fixture
        .sets
        .command_started(start("time-limit", "sleep 9999"));
    let timed = mint_party_id();
    fixture.sets.wrapper_started(
        session(),
        timed,
        None,
        WrapperCommand::Line("sleep 9999".to_owned()),
        Weak::new(),
    );
    fixture.sets.wrapper_exited(session(), timed, exit_code(0));
    let summary = "Stopped after 30 minutes";
    let stopped = ProviderCommandEnd {
        outcome: Some(ProviderCommandOutcome::Stopped),
        ..end(None, Some(summary))
    };
    fixture
        .sets
        .command_ended(&running(&fixture, "time-limit"), stopped);
    let (_, ending, kept) = next_ending(&mut fixture).await;
    assert_eq!(
        (ending.ending, kept.as_deref()),
        (CommandEnding::Failed, Some(summary))
    );

    // The person's move: a provider that cannot move a command refuses by capability, one that
    // says it no longer waits refuses as not in the foreground, and a moved row is in the
    // background, where a second move is refused without asking the provider.
    let unmovable = CommandStart {
        can_move_to_background: false,
        ..start("unmovable", "cargo build")
    };
    fixture.sets.command_started(unmovable);
    let refused = fixture
        .sets
        .move_to_background(&driver, session(), &command("unmovable"))
        .await;
    assert_eq!(
        refusal_code(refused.expect_err("refused")),
        RefusalCode::ProviderCapabilityUnsupported
    );
    let unmoved_driver = scripted_driver(&Arc::new(DriverScript::default()), false);
    fixture.sets.command_started(start("unmoved", "npm test"));
    let refused = fixture
        .sets
        .move_to_background(&unmoved_driver, session(), &command("unmoved"))
        .await;
    assert_eq!(
        refusal_code(refused.expect_err("refused")),
        RefusalCode::AgentCommandNotInForeground
    );
    fixture
        .sets
        .command_started(start("move-me", "npm run dev"));
    fixture
        .sets
        .move_to_background(&driver, session(), &command("move-me"))
        .await
        .expect("moved");
    let refused = fixture
        .sets
        .move_to_background(&driver, session(), &command("move-me"))
        .await;
    assert_eq!(
        refusal_code(refused.expect_err("refused")),
        RefusalCode::AgentCommandNotInForeground
    );
    assert_eq!(acts.asked(), ["stop", "stop", "background"]);

    // The person's write: refused for a command that takes no input, the provider's for one that
    // does, and an open prompt's answer, masked by its kind, the end of input answering it empty.
    let refused = fixture
        .sets
        .write(&driver, session(), &command("move-me"), input.clone())
        .await;
    assert_eq!(
        refusal_code(refused.expect_err("refused")),
        RefusalCode::AgentCommandTakesNoInput
    );
    let typed = CommandStart {
        accepts_input: true,
        ..start("typed", "python3")
    };
    fixture.sets.command_started(typed);
    fixture
        .sets
        .write(&driver, session(), &command("typed"), input.clone())
        .await
        .expect("written");
    assert_eq!(acts.asked().last(), Some(&"write"));
    // A wrapper that starts before its row pairs once the row comes.
    let push = mint_party_id();
    let paired = fixture.sets.wrapper_started(
        session(),
        push,
        None,
        WrapperCommand::Line("git push".to_owned()),
        Weak::new(),
    );
    assert!(!*paired.borrow());
    fixture.sets.command_started(start("asking", "git push"));
    assert!(*paired.borrow());
    // A waiting reading reaches the row.
    let reading = WaitingState {
        is_waiting: true,
        is_echo_off: true,
    };
    fixture.sets.waiting_read(session(), push, reading);
    let set = next_sent_set_where(&mut feed, |set| {
        set.iter()
            .any(|row| row.command_id == command("asking") && row.waiting_for_input)
    })
    .await;
    assert!(row(&set, "asking").echo_off && row(&set, "asking").prompt.is_none());
    fixture.sets.waiting_read(
        session(),
        push,
        WaitingState {
            is_waiting: false,
            is_echo_off: false,
        },
    );
    let answered = Arc::new(Mutex::new(None));
    let answer = Arc::clone(&answered);
    fixture.sets.prompt_opened(
        session(),
        push,
        mint_party_id(),
        NonEmptyText::new("Password for 'https://me@example.com': ".to_owned()).expect("text"),
        true,
        PromptAnswer::new(move |text| {
            *lock(&answer) = Some(text);
        }),
    );
    let set =
        next_sent_set_where(&mut feed, |set| set.iter().any(|row| row.prompt.is_some())).await;
    let asking = row(&set, "asking");
    assert!(asking.echo_off && asking.waiting_for_input);
    let end_of_input = CommandInput {
        device_id: DeviceId::new("device".to_owned()).expect("a device id"),
        transport_id: TransportId(1),
        text: None,
        is_end_of_input: true,
    };
    fixture
        .sets
        .write(&driver, session(), &command("asking"), end_of_input)
        .await
        .expect("answered");
    assert_eq!(lock(&answered).as_deref(), Some(""));
    assert_eq!(acts.asked().last(), Some(&"write"));

    // A stop awaiting the command's end accepts no more input.
    fixture
        .sets
        .stop(
            &driver,
            &running(&fixture, "typed"),
            CommandStopCause::Person,
        )
        .await
        .expect("stopped");
    let before = acts.asked();
    let refused = fixture
        .sets
        .write(&driver, session(), &command("typed"), input.clone())
        .await
        .expect_err("a stopping command refuses input");
    assert_eq!(refusal_code(refused), RefusalCode::AgentCommandTakesNoInput);
    assert_eq!(acts.asked(), before);

    // A reseed of background commands ends the background rows it does not list, leaving the
    // foreground ones: failed with no exit code, its wrapper's included, or by the person for one
    // stopping. A listed command the set lacks is added in the background.
    fixture
        .sets
        .stop(
            &driver,
            &running(&fixture, "missed"),
            CommandStopCause::Person,
        )
        .await
        .expect("stopped");
    let missed = mint_party_id();
    fixture.sets.wrapper_started(
        session(),
        missed,
        None,
        WrapperCommand::Line("npm run dev".to_owned()),
        Weak::new(),
    );
    fixture.sets.wrapper_exited(session(), missed, exit_code(5));
    fixture.sets.commands_listed(
        session(),
        &fixture.sets.running_starts(session()),
        ReseedScope::BackgroundCommands,
        vec![start("listed", "tail -f log")],
    );
    let mut ended = Vec::new();
    for _ in 0..2 {
        let (_, ending, _) = next_ending(&mut fixture).await;
        ended.push((ending.command_id, ending.ending, ending.exit_code));
    }
    ended.sort_by(|left, right| left.0.as_str().cmp(right.0.as_str()));
    assert_eq!(
        ended,
        [
            (command("missed"), CommandEnding::EndedByPerson, None),
            (command("move-me"), CommandEnding::Failed, None),
        ]
    );

    // A reseed of every command ends a foreground row it does not list too.
    fixture.sets.commands_listed(
        session(),
        &fixture.sets.running_starts(session()),
        ReseedScope::EveryCommand,
        ["asking", "listed", "typed", "unmovable"]
            .into_iter()
            .map(|id| start(id, id))
            .collect(),
    );
    let (_, ending, _) = next_ending(&mut fixture).await;
    assert_eq!(
        (ending.command_id, ending.ending, ending.exit_code),
        (command("unmoved"), CommandEnding::Failed, None)
    );

    // The provider's exit ends every row: a stopping one by the person, one whose wrapper reported
    // its exit by that code.
    fixture
        .sets
        .stop(
            &driver,
            &running(&fixture, "listed"),
            CommandStopCause::Person,
        )
        .await
        .expect("stopped");
    fixture.sets.wrapper_exited(session(), push, exit_code(128));
    fixture
        .sets
        .provider_exited(session(), &fixture.sets.running_starts(session()));
    let mut ended = Vec::new();
    for _ in 0..4 {
        let (_, ending, _) = next_ending(&mut fixture).await;
        ended.push((
            ending.command_id.as_str().to_owned(),
            ending.ending,
            ending.exit_code,
        ));
    }
    ended.sort_by(|left, right| left.0.cmp(&right.0));
    assert_eq!(
        ended,
        [
            ("asking".to_owned(), CommandEnding::Failed, exit_code(128)),
            ("listed".to_owned(), CommandEnding::EndedByPerson, None),
            ("typed".to_owned(), CommandEnding::EndedByPerson, None),
            ("unmovable".to_owned(), CommandEnding::Failed, None),
        ]
    );
}

// Fails when a feed holds a slow reader's output past the command's live tail, or loses the
// newest piece: after 300 KiB the reader's output ends with the last piece written and holds no
// more than the tail. Mutation: in `OutputRing::push`, drop the cut.
#[tokio::test]
async fn a_slow_reader_reads_the_live_tail_ending_with_the_last_piece() {
    let fixture = fixture();
    fixture.sets.command_started(start("loud", "yes"));
    let mut feed = fixture.sets.subscribe(session());
    next_sent_set_where(&mut feed, |_| true).await;
    let piece = "x".repeat(1023) + "\n";
    for _ in 0..300 {
        fixture
            .sets
            .publish_output(&running(&fixture, "loud"), piece.clone());
    }
    fixture
        .sets
        .publish_output(&running(&fixture, "loud"), "the end".to_owned());
    let AgentCommandSubscribeFrame::Output { data, .. } = next_sent_frame(&mut feed).await else {
        panic!("an output frame comes");
    };
    assert!(data.ends_with("the end"));
    assert!(data.len() <= 64 * 1024, "{} bytes", data.len());
}

// Fails when a wrapper pairs by its line alone, so two runs of one command share a row.
#[tokio::test]
async fn two_runs_of_one_command_each_settle_their_own_row() {
    let mut fixture = fixture();
    fixture.sets.command_started(start("first", "npm test"));
    fixture.sets.command_started(start("second", "npm test"));
    let mut feed = fixture.sets.subscribe(session());
    next_sent_set_where(&mut feed, |_| true).await;
    let [first, second] = std::array::from_fn(|_| mint_party_id());
    for party in [first, second] {
        fixture.sets.wrapper_started(
            session(),
            party,
            None,
            WrapperCommand::Line("npm test".to_owned()),
            Weak::new(),
        );
    }
    fixture.sets.wrapper_output(session(), second, "second's");
    assert_eq!(
        next_sent_frame(&mut feed).await,
        AgentCommandSubscribeFrame::Output {
            session_id: session(),
            command_id: command("second"),
            end_offset: SafeInt::from_usize("second's".len()),
            full_output_available: true,
            data: "second's".to_owned(),
        }
    );
    fixture.sets.wrapper_exited(session(), first, exit_code(0));
    fixture.sets.wrapper_exited(session(), second, exit_code(3));
    fixture
        .sets
        .provider_exited(session(), &fixture.sets.running_starts(session()));
    let mut ended = Vec::new();
    for _ in 0..2 {
        let (_, ending, _) = next_ending(&mut fixture).await;
        ended.push((ending.command_id, ending.ending, ending.exit_code));
    }
    assert_eq!(
        ended,
        [
            (command("first"), CommandEnding::Finished, exit_code(0)),
            (command("second"), CommandEnding::Failed, exit_code(3)),
        ]
    );
}

// Fails when a wrapper pairs with a row of another process's channel, at its start or at the
// row's: a staged review's command and the session's own with one line swap wrappers. Mutations:
// the channel check dropped from `wrapper_started`, and from `add_row`.
#[tokio::test]
async fn a_wrapper_pairs_only_with_a_row_of_its_own_channels_process() {
    let fixture = fixture();
    let apart_run = RunId::new("0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d10").expect("a run id");
    fixture.sets.apart_run_started(session(), apart_run);
    let [review, own, again] = std::array::from_fn(|_| mint_party_id());
    let line = || WrapperCommand::Line("git status".to_owned());
    // The session's own row comes first, so a line alone pairs the review's wrapper with it.
    fixture.sets.command_started(start("own", "git status"));
    let apart_start = |id: &str| CommandStart {
        run_id: apart_run,
        ..start(id, "git status")
    };
    fixture.sets.command_started(apart_start("review"));
    fixture
        .sets
        .wrapper_started(session(), review, Some(apart_run), line(), Weak::new());
    assert_eq!(
        fixture.sets.paired_wrapper(session(), &command("review")),
        Some(review)
    );
    assert_eq!(
        fixture.sets.paired_wrapper(session(), &command("own")),
        None
    );
    fixture
        .sets
        .wrapper_started(session(), own, None, line(), Weak::new());
    assert_eq!(
        fixture.sets.paired_wrapper(session(), &command("own")),
        Some(own)
    );
    // A wrapper of the session's own channel waits past the review's next row for its own.
    let paired = fixture
        .sets
        .wrapper_started(session(), again, None, line(), Weak::new());
    fixture.sets.command_started(apart_start("review-again"));
    assert!(!*paired.borrow());
    fixture
        .sets
        .command_started(start("own-again", "git status"));
    assert_eq!(
        fixture
            .sets
            .paired_wrapper(session(), &command("own-again")),
        Some(again)
    );
    assert_eq!(
        fixture
            .sets
            .paired_wrapper(session(), &command("review-again")),
        None
    );
}

// Fails when a task the background list showed before its start keeps no line, so the wrapper
// running it never pairs and its output, exit and prompts reach no row, or keeps no call, so its
// ending names none and a cut turn's ending lands in the log. Mutations: the early return in
// `command_started` for a row it holds; the row's call left as listed there; the ending built
// with no call in `end_row`.
#[tokio::test]
async fn a_task_listed_before_its_start_pairs_with_its_wrapper_at_the_start() {
    let mut fixture = fixture();
    let listed = CommandStart {
        line: None,
        is_backgrounded: true,
        ..start("task-1", "npm test")
    };
    fixture.sets.commands_listed(
        session(),
        &fixture.sets.running_starts(session()),
        ReseedScope::BackgroundCommands,
        vec![listed],
    );
    let task = mint_party_id();
    let paired = fixture.sets.wrapper_started(
        session(),
        task,
        None,
        WrapperCommand::Line("npm test".to_owned()),
        Weak::new(),
    );
    assert!(!*paired.borrow());
    let mut feed = fixture.sets.subscribe(session());
    let initial = next_sent_set_where(&mut feed, |_| true).await;
    assert_eq!(row(&initial, "task-1").tool_call_id, None);
    let call = ToolCallId::new("call-1".to_owned()).expect("a call id");
    fixture.sets.command_started(CommandStart {
        tool_call_id: Some(call.clone()),
        ..start("task-1", "npm test")
    });
    let linked = next_sent_set_where(&mut feed, |_| true).await;
    assert_eq!(row(&linked, "task-1").tool_call_id.as_ref(), Some(&call));
    assert_eq!(
        fixture.sets.paired_wrapper(session(), &command("task-1")),
        Some(task)
    );
    fixture
        .sets
        .command_ended(&running(&fixture, "task-1"), end(Some(0), None));
    let (_, ending, _) = next_ending(&mut fixture).await;
    assert_eq!(ending.tool_call_id, Some(call));
}

// Fails when a prompt after the person ended the command's input opens again, so each of ssh's
// retries raises a new prompt, or when an answer with text ends the prompts too. Mutations: the
// ended-input check dropped from `prompt_opened`; `is_input_ended` set true on every answer.
#[tokio::test]
async fn after_the_input_ends_a_commands_later_prompts_answer_empty_at_once() {
    let fixture = fixture();
    let acts = Arc::new(DriverScript::default());
    let driver = scripted_driver(&acts, true);
    fixture.sets.command_started(start("push", "git push"));
    let push_wrapper = mint_party_id();
    fixture.sets.wrapper_started(
        session(),
        push_wrapper,
        None,
        WrapperCommand::Line("git push".to_owned()),
        Weak::new(),
    );
    let answers = Arc::new(Mutex::new(Vec::new()));
    let prompt = |askpass: PartyId| {
        let answers = Arc::clone(&answers);
        fixture.sets.prompt_opened(
            session(),
            push_wrapper,
            askpass,
            NonEmptyText::new("Enter passphrase: ".to_owned()).expect("text"),
            true,
            PromptAnswer::new(move |text| lock(&answers).push((askpass, text))),
        );
    };
    let push = command("push");
    let write = |text: Option<&str>, is_end_of_input: bool| {
        fixture.sets.write(
            &driver,
            session(),
            &push,
            CommandInput {
                device_id: DeviceId::new("device".to_owned()).expect("a device id"),
                transport_id: TransportId(1),
                text: text.map(str::to_owned),
                is_end_of_input,
            },
        )
    };
    let [first, second, third] = std::array::from_fn(|_| mint_party_id());
    prompt(first);
    write(Some("wrong"), false).await.expect("answered");
    prompt(second);
    assert_eq!(
        lock(&answers).len(),
        1,
        "a prompt after a typed answer stays open"
    );
    write(None, true).await.expect("answered");
    prompt(third);
    assert_eq!(
        *lock(&answers),
        [
            (first, "wrong".to_owned()),
            (second, String::new()),
            (third, String::new())
        ]
    );
    assert_eq!(acts.asked(), Vec::<&str>::new());
}
