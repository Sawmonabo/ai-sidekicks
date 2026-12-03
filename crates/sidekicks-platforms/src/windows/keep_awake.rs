//! The daemon's idle prevention through its dedicated Windows thread.

use windows::core::HRESULT;
use windows_sys::Win32::Foundation::E_FAIL;
use windows_sys::Win32::System::Power::{
    ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, EXECUTION_STATE,
    SetThreadExecutionState,
};

use crate::keep_awake::KeepAwakePurpose;

/// Replaces the calling thread's idle prevention flags, clearing them for `None`.
/// Runs on the hold's dedicated thread and returns the system's error if the change is refused.
pub(crate) fn set_keep_awake(purpose: Option<KeepAwakePurpose>) -> Result<(), keepawake::Error> {
    set_execution_state(purpose, |flags| {
        // SAFETY: the flags are valid execution-state bits and affect only this thread.
        unsafe { SetThreadExecutionState(flags) }
    })
}

fn set_execution_state(
    purpose: Option<KeepAwakePurpose>,
    set_flags: impl FnOnce(EXECUTION_STATE) -> EXECUTION_STATE,
) -> Result<(), keepawake::Error> {
    let mut flags = ES_CONTINUOUS;
    if let Some(purpose) = purpose {
        flags |= ES_SYSTEM_REQUIRED;
        if purpose.keeps_display_awake() {
            flags |= ES_DISPLAY_REQUIRED;
        }
    }
    // The call replaces this thread's flags and returns its previous state.
    if set_flags(flags) == 0 {
        return Err(keepawake::SystemError::new(
            HRESULT(E_FAIL),
            "SetThreadExecutionState returned zero",
        )
        .into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };

    use super::{E_FAIL, HRESULT, set_execution_state};
    use crate::keep_awake::{KeepAwakeHold, KeepAwakePurpose};

    #[tokio::test]
    async fn changing_and_releasing_the_hold_replaces_the_threads_flags() {
        let states = Arc::new(Mutex::new(Vec::new()));
        let start = |refuses_release| {
            let observed = Arc::clone(&states);
            KeepAwakeHold::start(move || {
                let mut current = ES_CONTINUOUS;
                move |purpose| {
                    set_execution_state(purpose, |flags| {
                        observed
                            .lock()
                            .expect("the simulated state reads")
                            .push(flags);
                        if refuses_release && flags == ES_CONTINUOUS {
                            return 0;
                        }
                        std::mem::replace(&mut current, flags)
                    })
                }
            })
            .expect("the hold's thread starts")
        };

        let hold = start(false);
        hold.take(KeepAwakePurpose::AgentWorks).await.expect("held");
        hold.take(KeepAwakePurpose::OtherDevices)
            .await
            .expect("held");
        let hold = hold.release().await.expect("released");
        hold.take(KeepAwakePurpose::OtherDevices)
            .await
            .expect("held again");
        drop(hold);

        assert_eq!(
            *states.lock().expect("the simulated state reads"),
            [
                ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
                ES_CONTINUOUS | ES_SYSTEM_REQUIRED,
                ES_CONTINUOUS,
                ES_CONTINUOUS | ES_SYSTEM_REQUIRED,
                ES_CONTINUOUS,
            ]
        );

        let hold = start(true);
        hold.take(KeepAwakePurpose::AgentWorks).await.expect("held");
        let Err(keepawake::Error::System(error)) = hold.release().await else {
            panic!("the system's refusal reaches the caller");
        };
        assert_eq!(error.code(), HRESULT(E_FAIL));
        assert_eq!(Arc::strong_count(&states), 1, "the refusing worker exited");

        let hold = start(false);
        hold.take(KeepAwakePurpose::OtherDevices)
            .await
            .expect("a new worker can hold the machine awake");
        drop(hold.release().await.expect("the new worker can release"));
    }
}
