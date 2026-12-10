//! The answer of a provider's sign-in read: whether a sign-in is held.

/// What an authentication probe found. An indeterminate probe stays apart from a signed-out one,
/// so a person can tell probe health from credential state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverAuthProbeStatus {
    /// Signed in.
    Authenticated,
    /// Signed out.
    Unauthenticated,
    /// The probe could not be read.
    Indeterminate,
}

/// The answer of a zero-turn sign-in read; a turn mid-run whose credential expired is a recovery
/// condition, not this answer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DriverAuthProbeResult {
    /// What the read found.
    pub status: DriverAuthProbeStatus,
}
