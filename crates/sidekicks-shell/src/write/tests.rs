use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;

use alacritty_terminal::event::{Event, EventListener};
use bytes::Bytes;
use futures::FutureExt as _;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::jsonrpc::streaming::SubscriptionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::terminal::{TERMINAL_WRITE_MAX_BYTES, TerminalId};
use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::id::ClientUuid;
use sidekicks_ipc::registry::{HandlerError, TransportId};
use sidekicks_platforms::Spawner;
use sidekicks_terminal::raw::KeepAllOutput;
use sidekicks_terminal::{
    CommandLine, PasteCut, ScreenListener, ShellCommand, SpawnRequest, TerminalAnswers,
    TerminalError, TerminalEvent, TerminalHandle, TerminalOutput, TerminalWriteError, Terminals,
};
use tokio::runtime::Handle;

use super::{AdmittedShellWrite, ShellInput, ShellInputHooks, ShellWriteInput};
use crate::control_lease::{ShellConnection, ShellControlLease, ShellLeaseCaller};
use crate::paste::ShellPastePart;
use crate::record::holder_after;

const SESSION: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c9d0e";
const FIRST_PANE: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0001";
const SECOND_PANE: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0002";
const PASTE: &str = "0190f5a2-7c1e-7a3b-8d4e-5f6a7b8c0003";
/// How long the program may take to show each line the test waits for.
const OUTPUT_BOUND: Duration = Duration::from_secs(30);

/// The `shell` mode's stand-in's test, which the test shell starts through.
const SHELL_MODE_STAND_IN: &str = "write::tests::the_shell_mode_stand_in_starts_the_launched_shell";

/// Hands the screen copy's answers to the shell's input, as the shell's own listener does.
#[derive(Clone)]
struct AnswerThroughInput(Arc<ShellInput>);

impl EventListener for AnswerThroughInput {
    fn send_event(&self, event: Event) {
        if let Event::PtyWrite(answer) = event {
            self.0.answer(Bytes::from(answer));
        }
    }
}

impl ScreenListener for AnswerThroughInput {
    fn find_questions(&mut self, _output: &[u8], _ends: &mut Vec<usize>) {}

    fn answer_question(&mut self) {}
}

/// The device's connection `transport` writing through `pane`.
fn caller(transport: u64, pane: &str) -> ShellLeaseCaller {
    ShellLeaseCaller {
        connection: ShellConnection {
            device_id: DeviceId::new("device".to_owned()).expect("a device id"),
            transport_id: TransportId(transport),
        },
        output_subscription_id: SubscriptionId::new(pane).expect("a subscription id"),
    }
}

/// Admits one write of `data` from connection `transport` through `pane`, typed keys or, with
/// `paste`, a part's index and whether it ends the paste.
fn write(
    input: &Arc<ShellInput>,
    transport: u64,
    pane: &str,
    data: &str,
    paste: Option<(u64, bool)>,
) -> AdmittedShellWrite {
    let caller = caller(transport, pane);
    let data = data.to_owned();
    let write = match paste {
        None => ShellWriteInput::Keys(data),
        Some((part_index, is_last_part)) => ShellWriteInput::Paste(ShellPastePart {
            paste_id: ClientUuid::new(PASTE.to_owned()).expect("the paste id is a UUID"),
            data,
            part_index,
            is_last_part,
        }),
    };
    input
        .admit_write(caller, write)
        .expect("the write is admitted")
}

/// Reads the output until it holds `marker`, answering everything read so far.
async fn read_until(output: &mut TerminalOutput, text: &mut String, marker: &str) {
    tokio::time::timeout(OUTPUT_BOUND, async {
        while !text.contains(marker) {
            let event = output.next().await;
            let Some(TerminalEvent::Output(chunk)) = &event else {
                return Err(format!("the output ended before {marker:?}: {event:?}"));
            };
            text.push_str(&String::from_utf8_lossy(chunk));
        }
        Ok(())
    })
    .await
    .expect("the marker arrives in time")
    .expect("the output holds the marker");
}

#[test]
#[ignore = "run only as the shell mode's stand-in, in a test shell's terminal"]
fn the_shell_mode_stand_in_starts_the_launched_shell() {
    let error = sidekicks_platforms::run_shell_start_stand_in();
    panic!("the stand-in did not start the launched shell: {error:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn writes_from_two_connections_and_the_screen_s_answers_reach_the_program_in_admission_order()
{
    let folder = tempfile::tempdir().expect("a scratch folder");
    let recorded = folder.path().join("input");
    let terminals = Arc::new(Terminals::new(
        Spawner::new(Handle::current()).expect("the spawner starts"),
        CommandLine {
            program: "console-helper".to_owned(),
            arguments: Vec::new(),
        },
    ));
    let handle: Arc<OnceLock<TerminalHandle>> = Arc::default();
    let answers: Arc<OnceLock<TerminalAnswers>> = Arc::default();
    let terminal_id = TerminalId::new("terminal-1".to_owned()).expect("a terminal id");
    let lease = Arc::new(ShellControlLease::new(
        SessionId::new(SESSION).expect("a session id"),
        terminal_id.clone(),
        DeviceId::new("device-machine".to_owned()).expect("a device id"),
        Arc::new(|_change| async { Ok(()) }.boxed()),
        Arc::new(|_caller: &ShellLeaseCaller| Ok(())),
    ));
    let input = ShellInput::new(
        terminal_id,
        Arc::clone(&lease),
        ShellInputHooks {
            activity: tokio::sync::watch::Sender::default(),
            queue_write: Box::new({
                let terminals = Arc::clone(&terminals);
                let handle = Arc::clone(&handle);
                move |bytes, part| {
                    let handle = *handle.get().expect("writes come after the spawn");
                    let queued = match part {
                        Some(part) => terminals.queue_paste_part(handle, bytes, part),
                        None => terminals.queue_write(handle, bytes),
                    };
                    match queued {
                        Ok(write) => write.taken().boxed(),
                        Err(TerminalError::Write(error)) => async { Err(error) }.boxed(),
                        Err(_unknown) => async { Err(TerminalWriteError::Closed) }.boxed(),
                    }
                }
            }),
            cut_paste: Box::new({
                let terminals = Arc::clone(&terminals);
                let handle = Arc::clone(&handle);
                move |key| {
                    let terminals = Arc::clone(&terminals);
                    let handle = *handle.get().expect("writes come after the spawn");
                    async move { terminals.cut_paste(handle, key).await }.boxed()
                }
            }),
            queue_answer: Box::new({
                let answers = Arc::clone(&answers);
                move |answer| {
                    answers
                        .get()
                        .expect("the answers are set before the screen draws")
                        .queue(answer);
                }
            }),
            is_bracketed_paste_requested: Box::new(|| false),
        },
        Handle::current(),
    );

    let paste: Vec<String> = (b'a'..=b'd')
        .map(|letter| char::from(letter).to_string().repeat(51_200))
        .collect();
    let byte_count = "\x1b[?6c".len() + "one".len() + "two".len() + 4 * 51_200 + "three".len();
    let start = sidekicks_platforms::pass_through_start(SHELL_MODE_STAND_IN);
    let program = sidekicks_platforms::input_recorder(&recorded, byte_count);
    let shell = ShellCommand {
        program: program.program,
        arguments: program.arguments,
        environment: vec![("TERM".to_owned(), "xterm-256color".to_owned())],
        folder: folder.path().to_owned(),
        raw_command_tail: None,
    };
    let mut spawned = terminals
        .spawn(
            SpawnRequest {
                starts_with_agent: false,
                shell,
                working_directory: folder.path().to_owned(),
                rows: 24,
                columns: 80,
                shell_start: CommandLine {
                    program: start.program,
                    arguments: start.arguments,
                },
            },
            {
                let answers = Arc::clone(&answers);
                let input = Arc::clone(&input);
                move |terminal_answers| {
                    assert!(answers.set(terminal_answers).is_ok(), "one spawn");
                    AnswerThroughInput(input)
                }
            },
            KeepAllOutput,
        )
        .await
        .expect("the shell starts");
    assert!(handle.set(spawned.handle).is_ok(), "one spawn");
    let mut text = String::new();
    // The question comes before `ready`, so its answer is in line before any write.
    read_until(&mut spawned.output, &mut text, "ready").await;

    // Both connections of the device hold the shell, each through its own pane.
    for (transport, pane) in [(1, FIRST_PANE), (2, SECOND_PANE)] {
        lease
            .take(&caller(transport, pane), false)
            .await
            .expect("the device takes the shell");
    }
    const {
        assert!(
            TERMINAL_WRITE_MAX_BYTES > 51_200 + 2,
            "each paste part fits one write"
        );
    }

    let mut writes = vec![
        write(&input, 1, FIRST_PANE, "one", None),
        write(&input, 2, SECOND_PANE, "two", None),
    ];
    for (index, part) in paste.iter().enumerate() {
        writes.push(write(
            &input,
            1,
            FIRST_PANE,
            part,
            Some((index as u64, index == 3)),
        ));
    }
    writes.push(write(&input, 2, SECOND_PANE, "three", None));
    // Awaited last to first, so the order can only come from each write's admission, never its
    // poll.
    for admitted in writes.into_iter().rev() {
        tokio::time::timeout(OUTPUT_BOUND, admitted.answered())
            .await
            .expect("each write is taken in time")
            .expect("each write is answered");
    }
    read_until(&mut spawned.output, &mut text, "done").await;

    let mut expected = b"\x1b[?6cone".to_vec();
    expected.extend_from_slice(b"two");
    for part in &paste {
        expected.extend_from_slice(part.as_bytes());
    }
    expected.extend_from_slice(b"three");
    let written = std::fs::read(&recorded).expect("the program recorded its input");
    assert_eq!(written.len(), expected.len());
    assert!(
        written == expected,
        "the input arrived in admission order, the paste whole"
    );
}

#[tokio::test]
async fn keys_from_another_connection_mid_paste_go_in_after_its_one_end_mark() {
    for (index, expected) in [
        (1, b"\x1b[200~first last\x1b[201~typed".as_slice()),
        (0, b"\x1b[200~first \x1b[201~typed"),
        (2, b"\x1b[200~first \x1b[201~typed"),
    ] {
        let (input, lease, input_bytes) = recording_shell(PasteCut::Kept);
        for (transport, pane) in [(1, FIRST_PANE), (2, SECOND_PANE)] {
            lease
                .take(&caller(transport, pane), false)
                .await
                .expect("the device takes the shell");
        }

        let first = write(&input, 1, FIRST_PANE, "first ", Some((0, false)));
        let typed = write(&input, 2, SECOND_PANE, "typed", None);
        let foreign = write(&input, 2, SECOND_PANE, "foreign", Some((1, true)));
        let last = write(&input, 1, FIRST_PANE, "last", Some((index, true)));
        for (admitted, refused) in [
            (first, false),
            (foreign, true),
            (last, index != 1),
            (typed, false),
        ] {
            let answer = tokio::time::timeout(OUTPUT_BOUND, admitted.answered())
                .await
                .expect("no writes stay held after the owner finishes or loses its place");
            if refused {
                assert!(
                    matches!(answer, Err(HandlerError::Refused(reason)) if reason.code == RefusalCode::TerminalPasteEnded)
                );
            } else {
                answer.expect("the write is accepted");
            }
        }
        assert_eq!(
            input_bytes
                .lock()
                .expect("the recording is available")
                .as_slice(),
            expected
        );
    }
}

#[tokio::test]
async fn an_interrupt_key_mid_paste_goes_in_after_its_end_mark_and_its_rest_is_refused() {
    let (input, lease, input_bytes) = recording_shell(PasteCut::Cut {
        needs_end_mark: Some(true),
    });
    lease
        .take(&caller(1, FIRST_PANE), false)
        .await
        .expect("the device takes the shell");

    // Ctrl+C between the paste's two parts, whose last would run a command once pasted.
    let first = write(&input, 1, FIRST_PANE, "first ", Some((0, false)));
    let key = write(&input, 1, FIRST_PANE, "\u{3}", None);
    let rest = write(&input, 1, FIRST_PANE, "rm -rf ~\n", Some((1, true)));
    for admitted in [first, key] {
        tokio::time::timeout(OUTPUT_BOUND, admitted.answered())
            .await
            .expect("each write is taken in time")
            .expect("each write is answered");
    }
    let refused = tokio::time::timeout(OUTPUT_BOUND, rest.answered())
        .await
        .expect("the rest is answered in time")
        .expect_err("the cut paste's rest is refused");

    assert!(
        matches!(
            &refused,
            HandlerError::Refused(refusal)
                if refusal.code == RefusalCode::TerminalPasteInterrupted
        ),
        "the rest reads as cut, not as ended by a take"
    );
    let written = input_bytes
        .lock()
        .expect("no test panics holding the input")
        .clone();
    assert_eq!(written, b"\x1b[200~first \x1b[201~\x03");
}

#[tokio::test]
async fn a_take_by_another_device_mid_paste_writes_the_end_mark_before_its_first_byte() {
    let (input, lease, input_bytes) = recording_shell(PasteCut::Kept);
    lease
        .take(&caller(1, FIRST_PANE), false)
        .await
        .expect("the device takes the shell");
    let first = write(&input, 1, FIRST_PANE, "first ", Some((0, false)));
    tokio::time::timeout(OUTPUT_BOUND, first.answered())
        .await
        .expect("the first part is taken in time")
        .expect("the first part is answered");

    let other = ShellLeaseCaller {
        connection: ShellConnection {
            device_id: DeviceId::new("other-device".to_owned()).expect("a device id"),
            transport_id: TransportId(2),
        },
        output_subscription_id: SubscriptionId::new(SECOND_PANE).expect("a subscription id"),
    };
    lease
        .take(&other, true)
        .await
        .expect("the other device takes the shell");
    let typed = input
        .admit_write(other, ShellWriteInput::Keys("typed".to_owned()))
        .expect("the new holder's keys are admitted");
    tokio::time::timeout(OUTPUT_BOUND, typed.answered())
        .await
        .expect("the keys are taken in time")
        .expect("the keys are answered");
    let refused = input
        .admit_write(
            caller(1, FIRST_PANE),
            ShellWriteInput::Paste(ShellPastePart {
                paste_id: ClientUuid::new(PASTE.to_owned()).expect("the paste id is a UUID"),
                data: "last".to_owned(),
                part_index: 1,
                is_last_part: true,
            }),
        )
        .err()
        .expect("the ended paste's last part is refused");

    assert_eq!(refused.code, RefusalCode::TerminalPasteEnded);
    let written = input_bytes
        .lock()
        .expect("no test panics holding the input")
        .clone();
    assert_eq!(written, b"\x1b[200~first \x1b[201~typed");
}

/// A shell whose program asks for bracketed paste, whose terminal records each write's bytes and
/// answers every interrupt key's check with `cut`, and whose lease ends an open paste at each
/// change of holder as the shell's record does, with its lease and the recorded bytes.
fn recording_shell(
    cut: PasteCut,
) -> (Arc<ShellInput>, Arc<ShellControlLease>, Arc<Mutex<Vec<u8>>>) {
    let terminal_id = TerminalId::new("terminal-1".to_owned()).expect("a terminal id");
    let shell: Arc<OnceLock<Weak<ShellInput>>> = Arc::default();
    let lease = Arc::new(ShellControlLease::new(
        SessionId::new(SESSION).expect("a session id"),
        terminal_id.clone(),
        DeviceId::new("device-machine".to_owned()).expect("a device id"),
        Arc::new({
            let shell = Arc::clone(&shell);
            move |change| {
                if let Some(input) = shell.get().and_then(Weak::upgrade) {
                    input.close_open_paste(&holder_after(&change));
                }
                async { Ok(()) }.boxed()
            }
        }),
        Arc::new(|_caller: &ShellLeaseCaller| Ok(())),
    ));
    let input_bytes: Arc<Mutex<Vec<u8>>> = Arc::default();
    let input = ShellInput::new(
        terminal_id,
        Arc::clone(&lease),
        ShellInputHooks {
            activity: tokio::sync::watch::Sender::default(),
            queue_write: Box::new({
                let input_bytes = Arc::clone(&input_bytes);
                move |bytes, _part| {
                    input_bytes
                        .lock()
                        .expect("no test panics holding the input")
                        .extend_from_slice(&bytes);
                    async { Ok(()) }.boxed()
                }
            }),
            cut_paste: Box::new(move |_key| async move { Ok(cut) }.boxed()),
            queue_answer: Box::new(|_answer| {}),
            is_bracketed_paste_requested: Box::new(|| true),
        },
        Handle::current(),
    );
    shell
        .set(Arc::downgrade(&input))
        .expect("the shell's input is set once");
    (input, lease, input_bytes)
}
