use std::cell::Cell;

use rstest::rstest;
use sidekicks_contracts::plan::PlanHandOffStep;
use tokio::time::Instant;

use super::{HAND_OFF_STEPS_BOUND, within_bound};

/// How the bounded work ends.
#[derive(Clone, Copy, Debug)]
enum Work {
    /// It never finishes, the step under way moving on halfway to the deadline.
    NeverFinishes,
    /// It fails at once.
    FailsAtOnce,
    /// It answers at once.
    Answers,
}

#[derive(Debug, thiserror::Error)]
#[error("the work failed")]
struct WorkFailed;

#[rstest]
#[case::past_the_bound(
    Work::NeverFinishes,
    Err((PlanHandOffStep::TranscriptFile, "the step did not finish within 60 seconds"))
)]
#[case::failing_in_time(Work::FailsAtOnce, Err((PlanHandOffStep::Bind, "the work failed")))]
#[case::answering(Work::Answers, Ok(7))]
#[tokio::test(start_paused = true)]
async fn within_bound_names_the_step_under_way_with_its_cause(
    #[case] work: Work,
    #[case] expected: Result<u32, (PlanHandOffStep, &'static str)>,
) {
    let step = Cell::new(PlanHandOffStep::Bind);
    let deadline = Instant::now() + HAND_OFF_STEPS_BOUND;
    let running = async {
        match work {
            Work::NeverFinishes => {
                tokio::time::sleep(HAND_OFF_STEPS_BOUND / 2).await;
                step.set(PlanHandOffStep::TranscriptFile);
                std::future::pending::<Result<u32, WorkFailed>>().await
            }
            Work::FailsAtOnce => Err(WorkFailed),
            Work::Answers => Ok(7),
        }
    };
    let answer = tokio::time::timeout(
        HAND_OFF_STEPS_BOUND * 2,
        within_bound(deadline, || step.get(), running),
    )
    .await
    .expect("the bounded work answers by its deadline")
    .map_err(|failed| (failed.step, failed.cause.to_string()));
    assert_eq!(
        answer,
        expected.map_err(|(step, cause)| (step, cause.to_owned()))
    );
}
