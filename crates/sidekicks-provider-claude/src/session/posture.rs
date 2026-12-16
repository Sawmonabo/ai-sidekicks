//! Compares the posture a session was started with against the one a run asks for, and digests the
//! output schema so a change is noticed.

use serde_json::{Map, Value};
use sidekicks_contracts::canonical_json::{CanonicalizationRefusal, digest_canonical_json};
use sidekicks_contracts::free_form_string::FilesystemPath;
use sidekicks_contracts::provider::driver::capabilities::ExecutionPosture;

/// Names the first axis on which a run differs from the posture its session runs at, with both
/// values, or `None` when none does. Two levels can have identical writable roots, as when
/// a plain folder has no git folder to add at Sandboxed.
pub(crate) fn find_posture_divergence(
    run_posture: &ExecutionPosture,
    session_posture: &ExecutionPosture,
) -> Option<String> {
    if run_posture.permission_level() != session_posture.permission_level() {
        return Some(format!(
            "permissionLevel (run {}, session {})",
            <&'static str>::from(run_posture.permission_level()),
            <&'static str>::from(session_posture.permission_level())
        ));
    }
    let run_policy = run_posture.credential_policy_ref();
    let session_policy = session_posture.credential_policy_ref();
    if run_policy != session_policy {
        return Some(format!(
            "credentialPolicyRef (run {}, session {})",
            run_policy.as_str(),
            session_policy.as_str()
        ));
    }
    let run_roots = run_posture.writable_roots();
    let session_roots = session_posture.writable_roots();
    if do_writable_roots_differ(run_roots, session_roots) {
        return Some(format!(
            "writableRoots (run {}, session {})",
            write_roots_as_json(run_roots),
            write_roots_as_json(session_roots)
        ));
    }
    None
}

/// The lower-case hex SHA-256 of an output schema's canonical JSON bytes: key order does not change
/// it, array order does (it is meaningful in JSON Schema, as in `prefixItems`). Returns the
/// canonicalizer's refusal for a schema with no canonical form.
pub(crate) fn digest_output_schema(
    output_schema: &Map<String, Value>,
) -> Result<String, CanonicalizationRefusal> {
    let digest = digest_canonical_json(&Value::Object(output_schema.clone()))?;
    Ok(digest.as_str().to_owned())
}

// Order-insensitive but multiplicity-sensitive: a duplicated root is a different declaration.
fn do_writable_roots_differ(run_roots: &[FilesystemPath], spawn_roots: &[FilesystemPath]) -> bool {
    if run_roots.len() != spawn_roots.len() {
        return true;
    }
    let mut sorted_run: Vec<&FilesystemPath> = run_roots.iter().collect();
    let mut sorted_spawn: Vec<&FilesystemPath> = spawn_roots.iter().collect();
    sorted_run.sort_unstable();
    sorted_spawn.sort_unstable();
    sorted_run != sorted_spawn
}

fn write_roots_as_json(roots: &[FilesystemPath]) -> String {
    Value::Array(
        roots
            .iter()
            .map(|root| Value::String(root.as_str().to_owned()))
            .collect(),
    )
    .to_string()
}
