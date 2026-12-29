use sidekicks_contracts::provider::account::sign_in::ProviderSignInArm;
use sidekicks_contracts::sign_in_attempt::SignInAttemptCancelStatus;
use sidekicks_platforms::StopRefusingChild;
use sidekicks_provider::driver::contract::account::{ProviderSignInEnd, ProviderSignInInput as _};
use tokio::io::{AsyncReadExt as _, BufReader};
use tokio::sync::{mpsc, oneshot};

use crate::account::sign_in::process::{Output, SignInChild};
use crate::account::sign_in::{
    CONTROL_LINE_CAP, ClaudeSignInInput, ERROR_LINE_CAP, Flow, INPUT_CAPACITY, PROMPT_CAPACITY,
    STOP_GRACE, prompt_channel,
};

// Cancellation settles only after the child dies, including when graceful stop fails.
#[tokio::test(start_paused = true)]
async fn a_cancel_ends_the_flow_where_its_stop_fails() {
    let mut child = StopRefusingChild::start(false).expect("the stand-in starts");
    let input = child.child_mut().stdin.take().expect("its input is piped");
    let output = child
        .child_mut()
        .stdout
        .take()
        .expect("its output is piped");
    let errors = child
        .child_mut()
        .stderr
        .take()
        .expect("its error output is piped");
    let (prompts, _code_prompts) = prompt_channel::channel(PROMPT_CAPACITY);
    let (inputs, received) = mpsc::channel(INPUT_CAPACITY);
    let (end, completion) = oneshot::channel();
    let flow = Flow {
        child: SignInChild::Native(Box::new(child)),
        input: Some(Box::new(input)),
        output: BufReader::new(Box::new(output) as Output).take(CONTROL_LINE_CAP),
        errors: BufReader::new(Box::new(errors) as Output).take(ERROR_LINE_CAP),
        prompts,
        inputs: received,
        end,
    };
    // The task ends with the test's runtime.
    let _running = tokio::spawn(flow.run(ProviderSignInArm::Browser));

    let input = ClaudeSignInInput { inputs };
    // Skip the refused stop's grace, then give the OS real time to report the killed
    // child's exit before the flow's final wait expires.
    let (canceled, ()) = tokio::join!(input.cancel(), async {
        tokio::time::sleep(STOP_GRACE).await;
        tokio::time::resume();
    });

    assert_eq!(
        canceled.expect("the cancel is answered once the flow ended"),
        SignInAttemptCancelStatus::Canceled
    );
    assert_eq!(
        completion.await.expect("the flow answers its end"),
        ProviderSignInEnd::Canceled
    );
}
