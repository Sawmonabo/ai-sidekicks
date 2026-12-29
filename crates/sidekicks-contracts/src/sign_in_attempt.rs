//! What a brokered sign-in attempt answers, shared by the provider sign-in and the hosted
//! account's: how a cancel ended and how a pasted code's submit ended. Neither outcome is an error,
//! so a client racing a completion sees no refusal for losing. Both sign-ins also share the marker
//! their `Debug` prints in place of a pasted code's or token's text.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use crate::typescript::{Definition, TypeScriptModule, ts_constants};

ts_constants! {
    /// Every way a cancel ends, in declaration order.
    SIGN_IN_ATTEMPT_CANCEL_STATUSES = SignInAttemptCancelStatus::VARIANTS;
    /// Every way a code submit ends, in declaration order.
    SIGN_IN_CODE_SUBMIT_STATUSES = SignInCodeSubmitStatus::VARIANTS;
}

/// What `Debug` prints in place of a pasted code's or a pasted token's text.
pub(crate) const REDACTED_TEXT_MARKER: &str = "[REDACTED]";

/// How a cancel ended. `notFound` covers an attempt that already ended or never existed.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum SignInAttemptCancelStatus {
    /// The sign-in was ended.
    Canceled,
    /// No such attempt was open, or it had already ended.
    NotFound,
}

/// How a code submit ended. An incomplete paste or a state from another attempt answers
/// `mismatched`. An attempt that is not waiting for a code answers `notFound`.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema, VariantArray,
)]
#[serde(rename_all = "camelCase")]
pub enum SignInCodeSubmitStatus {
    /// The code was handed to the waiting sign-in.
    Submitted,
    /// The paste was incomplete or belonged to another sign-in. Nothing was redeemed.
    Mismatched,
    /// No attempt was waiting for a code.
    NotFound,
}

/// The TypeScript module of the sign-in attempt's outcomes.
pub(crate) const TYPESCRIPT_MODULE: TypeScriptModule = TypeScriptModule {
    path: "sign-in-attempt",
    doc: "What a brokered sign-in attempt answers, shared by the provider sign-in and the hosted \
          account's: how a cancel ended and how a pasted code's submit ended.",
    definitions: &[
        Definition::read::<SignInAttemptCancelStatus>(),
        Definition::read::<SignInCodeSubmitStatus>(),
    ],
    constants: TS_CONSTANTS,
    method_tables: &[],
};
