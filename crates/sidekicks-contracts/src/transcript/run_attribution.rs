//! Which run an event payload names. It reads the open record every event carries, so the
//! daemon's projection and any client reading raw events file a row under the same run, and fold
//! the same events into a run's own facts.

use serde_json::{Map, Value};

/// The payload key an event names its own run by, at its top and inside an ask's holder.
pub const TRANSCRIPT_RUN_PAYLOAD_KEY: &str = "runId";

/// The payload paths that name the run an event is its own, in the order they are read: `runId`,
/// and the `runId` of an ask's `holder`, which a workflow wait's holder does not carry.
pub const TRANSCRIPT_OWN_RUN_PAYLOAD_PATHS: [&[&str]; 2] = [
    &[TRANSCRIPT_RUN_PAYLOAD_KEY],
    &["holder", TRANSCRIPT_RUN_PAYLOAD_KEY],
];

/// The payload key an intervention names the run it targets by, read after the own-run paths: it
/// files the row under that run, so a guard skipping it would let intervention rows through the
/// `general` arm.
pub const TRANSCRIPT_TARGET_RUN_PAYLOAD_KEY: &str = "targetRunId";

/// The run a payload belongs to: its own run, else the run it targets, or `None` when it names
/// none. An event belongs to a run exactly when this answers a run id.
pub fn transcript_run_id_of(payload: Option<&Map<String, Value>>) -> Option<&str> {
    transcript_own_run_id_of(payload)
        .or_else(|| run_id_at(payload, &[TRANSCRIPT_TARGET_RUN_PAYLOAD_KEY]))
}

/// The run a payload names as its own: the first non-empty string at the own-run paths. An
/// intervention's `targetRunId` files its row under the run it targets but is not that run's own
/// event.
pub fn transcript_own_run_id_of(payload: Option<&Map<String, Value>>) -> Option<&str> {
    TRANSCRIPT_OWN_RUN_PAYLOAD_PATHS
        .iter()
        .find_map(|path| run_id_at(payload, path))
}

/// The member `payload` holds at `path`, one object member per step; `None` where a step is absent
/// or reaches into a value that is no object.
pub(crate) fn payload_member_at<'payload>(
    payload: &'payload Map<String, Value>,
    path: &[&str],
) -> Option<&'payload Value> {
    let (first, rest) = path.split_first()?;
    rest.iter()
        .try_fold(payload.get(*first)?, |member, key| member.get(*key))
}

/// The non-empty string `payload` holds at `path`.
fn run_id_at<'payload>(
    payload: Option<&'payload Map<String, Value>>,
    path: &[&str],
) -> Option<&'payload str> {
    payload_member_at(payload?, path)?
        .as_str()
        .filter(|run_id| !run_id.is_empty())
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::{Map, Value};

    use super::{transcript_own_run_id_of, transcript_run_id_of};

    /// The table the client's run-attribution suite reads too.
    const CASES: &str = include_str!("../../tests/fixtures/transcript/run-attribution.json");

    /// One case: a payload, the run it is filed under and the run it names as its own.
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct AttributionCase {
        note: String,
        payload: Option<Map<String, Value>>,
        run_id: Option<String>,
        own_run_id: Option<String>,
    }

    #[test]
    fn a_payload_names_its_run_as_the_client_reads_it() {
        let cases: Vec<AttributionCase> = serde_json::from_str(CASES).expect("the cases read");
        for case in cases {
            let payload = case.payload.as_ref();
            assert_eq!(
                transcript_run_id_of(payload),
                case.run_id.as_deref(),
                "{}",
                case.note
            );
            assert_eq!(
                transcript_own_run_id_of(payload),
                case.own_run_id.as_deref(),
                "{}",
                case.note
            );
        }
    }
}
