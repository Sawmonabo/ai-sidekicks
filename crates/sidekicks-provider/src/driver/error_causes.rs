//! The typed causes a driver error carries where its caller acts on more than a code: a provider
//! command that names no runnable build, a request the provider got with no answer back, a model
//! catalog that cannot be read, and a provider axis set to a value the provider does not offer;
//! the refusals every driver answers a provider's own failure, a refused side question and a run
//! on a session whose process is not running with.

use std::error::Error;
use std::io;

use serde_json::{Value, json};
use sidekicks_contracts::agent::definition::{AgentId, ToolName};
use sidekicks_contracts::app_identity::APP_DISPLAY_NAME;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::declaration::{ProviderOptionSettings, ProviderSessionOption};
use sidekicks_contracts::provider::driver::capabilities::ProviderModel;
use sidekicks_contracts::provider::driver::length_limits::PROVIDER_FAILURE_DETAIL_MAX_LEN;
use sidekicks_contracts::provider::driver::recovery::RecoveryCondition;
use sidekicks_contracts::provider::id::ProviderId;
use sidekicks_contracts::run::failure_cause::{DaemonFailureOrigin, RunFailureCause};
use sidekicks_contracts::run::queue::refusals::ProviderProcessEndedDetails;
use sidekicks_contracts::session::controls::events::{ProviderWarningSource, SessionNotice};
use sidekicks_contracts::session::controls::methods::SideQuestionId;
use sidekicks_contracts::session::id::SessionId;
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_contracts::wire::text::FreeFormText;
use sidekicks_ipc::domain_error::DomainError;
use sidekicks_std::error_description::describe_error;

use crate::driver::ProviderDescriptor;
use crate::driver::capabilities::model_for_binding;
use crate::driver::contract::error::{
    DriverError, SESSION_PROCESS_UNAVAILABLE_REASON, read_provider_words,
};
use crate::driver::session_control::DriverResumeResult;

/// The configured provider command names no runnable build, or one whose real path cannot be
/// read. It carries the command as the person configured it, never a path they did not type.
#[derive(Debug, thiserror::Error)]
#[error("the provider command {requested_command:?} names no runnable build")]
pub struct ExecutableUnresolvable {
    /// The provider.
    pub provider: ProviderId,
    /// The command as configured: a bare name or a path.
    pub requested_command: String,
    /// Whether the system reads the command as a path the person typed, rather than a bare name
    /// searched for.
    pub is_typed_path: bool,
    /// Whether a build the command names was found, one that then could not be resolved or
    /// started.
    pub is_build_found: bool,
    /// Why it resolves to no build: none was found, or its real path could not be read.
    #[source]
    pub cause: io::Error,
}

/// The provider's model catalog reply could not be read whole: no list, an entry it cannot name,
/// an id listed twice, a page cursor repeated, or more pages or rows than a catalog holds. The
/// catalog is refused, never kept short.
#[derive(Debug, thiserror::Error)]
#[error("the provider's {reply_name} reply could not be read: {detail}")]
pub struct ModelCatalogUnreadable {
    /// The provider.
    pub provider: ProviderId,
    /// The provider's name for the reply, as its wire spells it.
    pub reply_name: &'static str,
    /// What in the reply could not be read, naming the row, the cursor or the counts, in the
    /// daemon's own words.
    pub detail: String,
}

/// A provider axis an agent's request set to a value the provider does not offer now, naming the
/// agent the refusal answers for.
#[derive(Debug, thiserror::Error)]
#[error("the provider does not offer {value} on its {axis} axis")]
pub struct ProviderAxisInvalid {
    /// The agent whose binding set the axis.
    pub agent_id: AgentId,
    /// The request's member the value was set on.
    pub axis: ProviderAxis,
    /// The value as the request set it.
    pub value: Value,
    /// A native refusal keeps the provider's words and original error in the chain.
    #[source]
    pub cause: Option<Box<dyn Error + Send + Sync>>,
}

/// The request members that set a provider axis, named as the request names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, strum::Display, strum::IntoStaticStr)]
#[strum(serialize_all = "camelCase")]
pub enum ProviderAxis {
    /// The provider.
    ProviderName,
    /// The model.
    ModelId,
    /// The model's larger context window.
    LargerWindow,
    /// The output speed.
    OutputSpeed,
    /// A session option.
    Options,
}

/// The request went out to the provider and no answer came back: its deadline passed or the link
/// broke first, so the provider may still act on it. Only the driver knows the request was
/// written; a caller holding what the request carried keeps it until the provider's own record
/// says what became of it, and never sends it again blind.
#[derive(Debug, thiserror::Error)]
#[error("the provider got the request and no answer came")]
pub struct RequestUnanswered {
    /// The refusal the call answers with, `provider.timeout` or `provider.unavailable`.
    #[source]
    pub refusal: DomainError,
}

/// A failure the provider itself sent words for: those words, read as [`read_provider_words`]
/// reads them, over the failure. The one carrier of a provider's own words in a failure's chain,
/// which [`read_provider_failure_words`] reads.
#[derive(Debug, thiserror::Error)]
#[error("{}", .words.as_str())]
pub struct ProviderFailureWords {
    words: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    #[source]
    failure: Box<dyn Error + Send + Sync>,
}

impl ProviderFailureWords {
    /// `failure` under the provider's own `words`, or `failure` alone where nothing of them is
    /// left once read.
    pub fn over(
        words: &str,
        failure: impl Into<Box<dyn Error + Send + Sync>>,
    ) -> Box<dyn Error + Send + Sync> {
        let failure = failure.into();
        match read_provider_words(words) {
            Some(words) => Box::new(Self { words, failure }),
            None => failure,
        }
    }
}

/// The provider's own words the first [`ProviderFailureWords`] in `error`'s chain carries, `error`
/// itself included; `None` where none does.
pub fn read_provider_failure_words<'error>(
    error: &'error (dyn Error + 'static),
) -> Option<&'error FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>> {
    std::iter::successors(Some(error), |&current| current.source())
        .find_map(|current| current.downcast_ref::<ProviderFailureWords>())
        .map(|carried| &carried.words)
}

/// A resume that failed with `error` and needs `recovery_condition`: the error in the daemon's
/// words, and the provider's own where its chain carries them.
pub fn failed_resume(
    recovery_condition: RecoveryCondition,
    error: &(dyn Error + 'static),
) -> DriverResumeResult {
    DriverResumeResult::Failed {
        carried_continue: None,
        recovery_condition,
        failure: describe_error(error),
        provider_failure_detail: read_provider_failure_words(error).cloned(),
    }
}

/// The driver failure a caller of a failed resume answers with: the resume's `failure`, under the
/// provider's own words where it gave any.
pub fn failed_resume_error(
    failure: &str,
    provider_failure_detail: Option<&FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>>,
) -> DriverError {
    let failure = failure.to_owned();
    DriverError::Internal(match provider_failure_detail {
        Some(words) => ProviderFailureWords::over(words.as_str(), failure),
        None => failure.into(),
    })
}

/// A provider failure's refusal with `code` and `message`: the provider as its field and, where
/// the provider itself sent `provider_words`, those words as `providerFailureDetail`, the failure
/// kept as its source under a [`ProviderFailureWords`] that carries them. Words of the daemon's
/// own never go in `providerFailureDetail`.
pub fn provider_failure_refusal(
    provider: &ProviderId,
    message: &str,
    code: RefusalCode,
    provider_words: Option<&str>,
    error: impl Error + Send + Sync + 'static,
) -> DomainError {
    let source = match provider_words {
        Some(words) => ProviderFailureWords::over(words, error),
        None => Box::new(error),
    };
    let mut detail = json!({ "providerId": provider.as_str() });
    if let Some(words) = read_provider_failure_words(&*source) {
        detail["providerFailureDetail"] = Value::from(words.as_str());
    }
    DomainError::new(message, code)
        .with_detail(detail)
        .with_source(source)
}

/// Where an opening's failure can be reported.
#[derive(Clone, Copy)]
pub enum RecoveryOrigin {
    /// The new run records a setup failure alongside its opening message.
    RunStart,
    /// A failed continuation leaves the old run at its previous wait or interruption.
    Continue,
    /// No one requested this restart or reconnection.
    Automatic,
}

/// The conversation a recovery notice should direct the person to.
pub enum RecoveryTarget<'a> {
    /// The session's current conversation.
    Lead,
    /// The agent's own conversation in this session.
    Independent(&'a ToolName),
    /// A destination whose hand-over could not open its previous conversation.
    SwitchDestination,
}

#[derive(Debug, thiserror::Error)]
#[error("the run could not start")]
struct SetupRefusal {
    code: RefusalCode,
    message: FreeFormText<PROVIDER_FAILURE_DETAIL_MAX_LEN>,
    #[source]
    source: Box<dyn Error + Send + Sync>,
}

impl SetupRefusal {
    fn find<'error>(error: &'error (dyn Error + 'static)) -> Option<&'error Self> {
        std::iter::successors(Some(error), |&cause| cause.source())
            .find_map(|cause| cause.downcast_ref::<Self>())
    }
}

/// Keep a local setup explanation through transparent error wrappers. The underlying
/// diagnostic stays in the service, even when it contains provider or repository data.
pub(crate) fn setup_refusal(
    message: &str,
    code: RefusalCode,
    source: Box<dyn Error + Send + Sync>,
) -> DomainError {
    DomainError::new(message, code).with_source(SetupRefusal {
        code,
        message: read_provider_words(message).expect("a setup explanation is nonblank"),
        source,
    })
}

/// The driver's own explanation of a failed setup, if it supplied one for this action.
pub fn driver_setup_failure(error: &(dyn Error + 'static)) -> Option<RunFailureCause> {
    let refusal = SetupRefusal::find(error)?;
    Some(RunFailureCause::SetupFailed {
        origin: DaemonFailureOrigin::Value,
        code: Some(
            FreeFormText::new(refusal.code.as_str().to_owned())
                .expect("a refusal code fits the wire handle"),
        ),
        message: refusal.message.clone(),
    })
}

/// Keep the driver's setup guidance on a failed start and on an explicit resume.
/// Only the app's explanation travels with the refusal. The cause stays in the service.
pub fn provider_setup_refusal(
    provider: &ProviderDescriptor,
    message: &str,
    error: impl Error + Send + Sync + 'static,
) -> DriverError {
    let refusal = setup_refusal(message, RefusalCode::ProviderUnavailable, Box::new(error))
        .with_detail(json!({ "providerId": provider.provider_id().as_str() }));
    with_fallback_action(refusal, message).into()
}

/// The provider explicitly rejected the handshake itself. A failed connection, an unreadable
/// reply or an unavailable optional operation cannot establish this.
pub fn incompatible_handshake(
    provider: &ProviderDescriptor,
    error: impl Error + Send + Sync + 'static,
) -> DriverError {
    let message = format!(
        "Update {APP_DISPLAY_NAME} to use this version of {}",
        provider.name
    );
    provider_setup_refusal(provider, &message, error)
}

#[derive(Debug, thiserror::Error)]
#[error("the original {provider} conversation has an active goal")]
struct ActiveGoal {
    provider: &'static str,
}

/// Refuse a resume that could continue a goal before the conversation is ready.
/// A direct caller can act on the lead. A notice needs the actual target instead.
pub fn active_goal_refusal(provider: &ProviderDescriptor) -> DriverError {
    actionable_refusal(
        &provider.provider_id(),
        "Use /goal pause before reopening. Use /goal resume once it opens.",
        RefusalCode::ProviderUnavailable,
        ActiveGoal {
            provider: provider.name,
        },
    )
    .into()
}

/// A next step the driver names for the person, separate from provider details.
pub(crate) fn fallback_action(refusal: &DomainError) -> Option<&str> {
    refusal.detail.as_ref()?.get("fallbackAction")?.as_str()
}

impl DriverError {
    /// The refusal reported for a confirmed or unanswered provider request.
    pub(crate) fn request_refusal(&self) -> Option<&DomainError> {
        match self {
            Self::Refused(refusal) => Some(refusal),
            Self::Unanswered(error) => Some(&error.refusal),
            Self::SteerTurnEnded(_)
            | Self::RunRefused(_)
            | Self::CapabilityProbe(_)
            | Self::ExecutableUnresolvable(_)
            | Self::ModelCatalogUnreadable(_)
            | Self::ProviderAxisInvalid(_)
            | Self::RuleNotKept(_)
            | Self::SkillNotListed(_)
            | Self::NoPersonServerEntry(_)
            | Self::SignInFailed(_)
            | Self::SessionTurnInFlight { .. }
            | Self::Internal(_) => None,
        }
    }

    /// Only a confirmed refusal can leave the live conversation untouched.
    /// An unanswered request can already have changed it.
    pub fn recovery_action(&self) -> Option<&str> {
        let Self::Refused(refusal) = self else {
            return None;
        };
        fallback_action(refusal)
    }

    /// Only a continuation needs a notice for a setup refusal. A new run records its own
    /// failure and automatic recovery keeps history accessible without update prompts.
    pub fn recovery_notice(
        &self,
        session_id: SessionId,
        target: RecoveryTarget<'_>,
        origin: RecoveryOrigin,
    ) -> Option<SessionNotice> {
        let action = self.recovery_action()?;
        if !matches!(origin, RecoveryOrigin::Continue) && SetupRefusal::find(self).is_some() {
            return None;
        }
        let goal = self
            .source()
            .and_then(|cause| cause.downcast_ref::<ActiveGoal>());
        let text = match (target, goal) {
            (RecoveryTarget::SwitchDestination, Some(goal)) => read_provider_words(&format!(
                "Pause the goal in the original {} conversation with /goal pause before \
                 switching back.",
                goal.provider
            )),
            (RecoveryTarget::Independent(name), Some(_)) => read_provider_words(&format!(
                "Use /goal pause in the conversation with {}. Use /goal resume there once it \
                 opens.",
                name.as_str()
            )),
            (RecoveryTarget::Independent(name), None) => {
                read_provider_words(&format!("{} · {action}", name.as_str()))
            }
            _ => read_provider_words(action),
        }?;
        Some(SessionNotice::ProviderWarning {
            session_id,
            source: ProviderWarningSource::Refusal,
            text: Some(text),
            details: read_provider_failure_words(self).cloned(),
        })
    }
}

/// A local explanation belongs in `fallbackAction`. Only the provider's
/// words already carried by the failure can populate `providerFailureDetail`.
pub fn actionable_refusal(
    provider: &ProviderId,
    explanation: &str,
    code: RefusalCode,
    error: impl Error + Send + Sync + 'static,
) -> DomainError {
    let refusal = provider_failure_refusal(provider, explanation, code, None, error);
    with_fallback_action(refusal, explanation)
}

fn with_fallback_action(mut refusal: DomainError, explanation: &str) -> DomainError {
    refusal
        .detail
        .get_or_insert_with(Default::default)
        .insert("fallbackAction".into(), Value::from(explanation));
    refusal
}

/// A fresh attempt to restart a failed provider ended in another process exit.
pub fn provider_process_ended(
    provider: &ProviderId,
    cause: impl Error + Send + Sync + 'static,
) -> DomainError {
    DomainError::new(
        "The provider's process ended again as it started, so the message was not sent.",
        RefusalCode::ProviderProcessEnded,
    )
    .with_detail(ProviderProcessEndedDetails {
        provider: provider.clone(),
    })
    .with_source(cause)
}

/// The refusal of a call on a session whose provider process is down, starting or ending, or did
/// not come back within the bound its caller set: `provider.unavailable` with the reason
/// `sessionProcessUnavailable`, which a later send may clear.
pub fn session_process_unavailable(session_id: SessionId) -> DomainError {
    DomainError::new(
        "The session's provider process is not running",
        RefusalCode::ProviderUnavailable,
    )
    .with_detail(json!({
        "sessionId": session_id,
        "reason": SESSION_PROCESS_UNAVAILABLE_REASON,
    }))
}

/// The refusal of a side question the model refused: `session.sideQuestion.refused`, naming the
/// session and the question, with the refusal as the driver read it as `cause`.
pub fn side_question_refusal(
    session_id: SessionId,
    side_question_id: SideQuestionId,
    cause: &RunFailureCause,
) -> DomainError {
    DomainError::new(
        "The model refused the side question",
        RefusalCode::SessionSideQuestionRefused,
    )
    .with_detail(json!({
        "sessionId": session_id,
        "sideQuestionId": side_question_id,
        "cause": cause,
    }))
}

impl ProviderAxisInvalid {
    /// The refusal of a binding that names `provider`, which no registered driver answers, for
    /// the agent `agent_id`.
    pub fn provider_not_registered(agent_id: AgentId, provider: &ProviderId) -> Self {
        Self {
            agent_id,
            axis: ProviderAxis::ProviderName,
            value: json!(provider.as_str()),
            cause: None,
        }
    }

    /// Checks a binding's session options against `options`, the ones its driver declares:
    /// refuses the first option the driver does not declare, or whose value its declaration
    /// refuses.
    pub fn check_options(
        agent_id: AgentId,
        option_settings: Option<&ProviderOptionSettings>,
        options: &[ProviderSessionOption],
    ) -> Result<(), Self> {
        for setting in option_settings.map_or(&[][..], ProviderOptionSettings::as_slice) {
            let is_offered = options
                .iter()
                .find(|option| option.id == setting.id)
                .is_some_and(|option| option.check_value(&setting.value).is_ok());
            if !is_offered {
                return Err(Self {
                    agent_id,
                    axis: ProviderAxis::Options,
                    value: json!(setting),
                    cause: None,
                });
            }
        }
        Ok(())
    }

    /// An explicit reset remains available after a model or account loses its tiers.
    /// Fails when the driver has no current evidence for a new selection on this model.
    pub fn check_output_speed(
        agent_id: AgentId,
        speed: &str,
        models: &[ProviderModel],
        model_id: &str,
        larger: bool,
        standard: &str,
    ) -> Result<(), Self> {
        if speed == standard
            || model_for_binding(models, model_id, larger).is_some_and(|row| {
                row.output_speed_levels
                    .iter()
                    .flatten()
                    .any(|level| level.id.as_str() == speed)
                    || row
                        .unlisted_output_speed
                        .as_ref()
                        .is_some_and(|id| id.as_str() == speed)
            })
        {
            return Ok(());
        }
        Err(Self::output_speed(agent_id, speed))
    }

    /// The chosen speed is unavailable on the model or account serving this agent.
    pub fn output_speed(agent_id: AgentId, speed: &str) -> Self {
        Self {
            agent_id,
            axis: ProviderAxis::OutputSpeed,
            value: json!(speed),
            cause: None,
        }
    }

    /// Checks a binding's larger `window`, in tokens, against the catalog: refused unless the
    /// provider lists a larger-window row for the binding's model.
    pub(crate) fn check_larger_window(
        agent_id: AgentId,
        window: SafeInt<1>,
        has_larger_row: bool,
    ) -> Result<(), Self> {
        if has_larger_row {
            return Ok(());
        }
        Err(Self {
            agent_id,
            axis: ProviderAxis::LargerWindow,
            value: json!(window),
            cause: None,
        })
    }

    /// Checks a retained model against the destination catalog. Refuses a model the
    /// provider does not offer on the destination account.
    pub fn check_model_listed(
        agent_id: AgentId,
        model_id: &str,
        is_listed: bool,
    ) -> Result<(), Self> {
        if is_listed {
            return Ok(());
        }
        Err(Self {
            agent_id,
            axis: ProviderAxis::ModelId,
            value: json!(model_id),
            cause: None,
        })
    }
}

impl ExecutableUnresolvable {
    /// Whether the provider is not installed: a bare command name no search found, as against a
    /// typed path that does not run or a build found that the system cannot resolve or start.
    pub fn is_not_installed(&self) -> bool {
        !self.is_typed_path && !self.is_build_found && self.cause.kind() == io::ErrorKind::NotFound
    }

    /// The refusal a call answers with, naming the command as configured:
    /// `provider.commandPath.notRunnable` for a typed path, else `provider.unavailable`.
    pub(crate) fn into_refusal(self) -> DomainError {
        let refusal = if self.is_typed_path {
            DomainError::new(
                "Nothing runnable sits at the command path the person typed",
                RefusalCode::ProviderCommandPathNotRunnable,
            )
        } else {
            DomainError::new(
                "The provider's command names no runnable build",
                RefusalCode::ProviderUnavailable,
            )
        };
        refusal
            .with_detail(json!({
                "providerId": self.provider.as_str(),
                "requestedCommand": self.requested_command.as_str(),
            }))
            .with_source(self)
    }
}

/// The driver's answer when the request went out and no answer came, as tests hand it back.
#[cfg(any(test, feature = "test-support"))]
pub fn unanswered() -> DriverError {
    DriverError::from(RequestUnanswered {
        refusal: DomainError::new("the provider did not answer", RefusalCode::ProviderTimeout),
    })
}
