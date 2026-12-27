use std::sync::{Arc, Mutex, Weak};

use sidekicks_contracts::trust_statement::DeviceId;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_ipc::registry::TransportId;
use sidekicks_std::mutex_lock::lock;

use super::{DriverScript, fixture, request, scripted_driver, session, start};
use crate::command::channel::{PartyId, mint_party_id};
use crate::command::running_set::{CommandInput, PromptAnswer, WrapperCommand};
use crate::port::running_command_publisher::RunningCommandPublisher as _;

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
    let write = |prompt_id: PartyId, text: Option<&str>, is_end_of_input: bool| {
        fixture.sets.write(
            &driver,
            request(&fixture, "push"),
            CommandInput {
                prompt_id: Some(prompt_id),
                device_id: DeviceId::new("device".to_owned()).expect("a device id"),
                transport_id: TransportId(1),
                text: text.map(str::to_owned),
                is_end_of_input,
            },
        )
    };
    let [first, second, third] = std::array::from_fn(|_| mint_party_id());
    prompt(first);
    write(first, Some("wrong"), false).await.expect("answered");
    prompt(second);
    assert_eq!(
        lock(&answers).len(),
        1,
        "a prompt after a typed answer stays open"
    );
    write(second, None, true).await.expect("answered");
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
