use std::time::Duration;

use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::run::queue::{MessageText, QueueItemId};
use sidekicks_contracts::wire::id::mint_uuid_v7;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::run_control::{ResumeRunParams, WaitingMessage};
use sidekicks_std::mutex_lock::lock;

use crate::session::scripted::ScriptedSession;
#[tokio::test]
async fn a_reset_word_with_files_writes_and_records_nothing() {
    let session = ScriptedSession::new().await;
    let file = session.attachments.slow_file(Duration::ZERO);
    let words = "/clear now";
    let message_id =
        QueueItemId::new(&mint_uuid_v7().to_string()).expect("a minted UUID is an item id");
    let writes_before = session.channel.writes().len();

    let run_id = session.hold_lead_turn("lead");
    let refused = session
        .parts
        .run_controls
        .resume_run(ResumeRunParams {
            independent_owner: None,
            session_id: session.session_id,
            run_id,
            messages: vec![WaitingMessage {
                origin: sidekicks_provider::outbound_text::OutboundTextOrigin::HumanText,
                id: message_id,
                content: MessageText::new(words.to_owned()).expect("the words are a message"),
                attachments: vec![file],
                skills: Vec::new(),
            }],
            is_continuation_owed: false,
        })
        .await;
    match refused {
        Err(DriverError::Refused(refusal)) => {
            assert_eq!(refusal.code, RefusalCode::SessionMessageResetRefused);
        }
        other => panic!("the reset word should be refused: {other:?}"),
    }
    assert_eq!(session.channel.writes().len(), writes_before);
    assert!(
        lock(&session.start.prompts)
            .newest_for(session.session_id)
            .is_none()
    );
}
