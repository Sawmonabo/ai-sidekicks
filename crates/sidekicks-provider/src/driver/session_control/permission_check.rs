//! A level decision is valid only for the payer and model that were checked.
//! A reported change also belongs to the process that reported it.

use std::fmt;
use std::sync::{Arc, OnceLock};

use futures::future::BoxFuture;
use sidekicks_contracts::agent::definition::binding::ProviderToken;
use sidekicks_contracts::jsonrpc::refusal::RefusalCode;
use sidekicks_contracts::provider::account::record::ProviderAccountId;
use sidekicks_contracts::session::controls::methods::{PermissionLevel, SessionMode};
use sidekicks_contracts::wire::integer::SafeInt;
use sidekicks_ipc::domain_error::DomainError;

use crate::driver::contract::error::DriverError;
use crate::driver::contract::params_and_results::ProviderReportedLevel;
use crate::process_identity::ProviderProcessIdentity;

/// A short-lived check passed down to the actor that actually changes permissions.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionCheck {
    selection: Option<Selection>,
    report: Option<ReportCheck>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReportCheck {
    Pending(ProviderReportedLevel),
    Revert {
        adopted: ProviderReportedLevel,
        mode: SessionMode,
    },
}

#[derive(Clone)]
struct Selection {
    level: PermissionLevel,
    prior: Arc<OnceLock<PriorModel>>,
    rolling_back: bool,
    account: ProviderAccountId,
    model: ProviderToken,
    larger_window: Option<SafeInt<1>>,
    current: Arc<dyn Fn() -> BoxFuture<'static, bool> + Send + Sync>,
}

struct PriorModel {
    process: ProviderProcessIdentity,
    model: String,
    window: Option<SafeInt<1>>,
}

impl fmt::Debug for Selection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Selection")
            .field("level", &self.level)
            .field("rolling_back", &self.rolling_back)
            .field("account", &self.account)
            .field("model", &self.model)
            .field("larger_window", &self.larger_window)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Selection {
    fn eq(&self, other: &Self) -> bool {
        self.level == other.level
            && self.rolling_back == other.rolling_back
            && self.account == other.account
            && self.model == other.model
            && self.larger_window == other.larger_window
            && Arc::ptr_eq(&self.current, &other.current)
    }
}
impl Eq for Selection {}

impl PermissionCheck {
    /// Bind a permission move to its original database snapshot.
    pub fn selection(
        level: PermissionLevel,
        account: ProviderAccountId,
        model: ProviderToken,
        larger_window: Option<SafeInt<1>>,
        current: impl Fn() -> BoxFuture<'static, bool> + Send + Sync + 'static,
    ) -> Self {
        Self {
            selection: Some(Selection {
                level,
                prior: Arc::default(),
                rolling_back: false,
                account,
                model,
                larger_window,
                current: Arc::new(current),
            }),
            report: None,
        }
    }

    /// The prior model stays local to the move until the guarded write settles.
    pub fn remember_model(
        &self,
        process: ProviderProcessIdentity,
        model: &str,
        window: Option<SafeInt<1>>,
    ) {
        if let Some(scope) = &self.selection
            && !scope.rolling_back
        {
            scope.prior.get_or_init(|| PriorModel {
                process,
                model: model.to_owned(),
                window,
            });
        }
    }

    /// A failed publication can undo only the change this move actually made.
    pub fn rollback(&self) -> Option<Self> {
        let mut scope = self.selection.clone()?;
        scope.prior.get()?;
        scope.rolling_back = true;
        Some(Self {
            selection: Some(scope),
            report: None,
        })
    }

    /// Whether the move restores a paired model and reviewer.
    pub fn rolling_back(&self) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|scope| scope.rolling_back)
    }

    /// A mode send must not attach a different reviewer to the checked model.
    pub fn matches_level(&self, level: PermissionLevel) -> bool {
        self.selection
            .as_ref()
            .is_some_and(|scope| !scope.rolling_back && scope.level == level)
    }

    /// Keep the exact report even if no additional authority is needed.
    pub fn reported(check: Option<Self>, report: ProviderReportedLevel) -> Self {
        Self {
            selection: check.and_then(|guard| guard.selection),
            report: Some(ReportCheck::Pending(report)),
        }
    }

    /// Correct only the process that adopted this report, while it still runs those settings.
    pub fn revert(adopted: ProviderReportedLevel, mode: SessionMode) -> Self {
        Self {
            selection: None,
            report: Some(ReportCheck::Revert { adopted, mode }),
        }
    }

    /// Whether a failed move leaves this process on an uncommitted provider report.
    pub fn reverts_report(&self, process: ProviderProcessIdentity) -> bool {
        matches!(self.report, Some(ReportCheck::Revert { adopted, .. }) if adopted.process == process)
    }

    /// A reported level and its mode belong to the same move.
    pub fn report_mode(&self, adopting: bool) -> Option<SessionMode> {
        match self.report? {
            ReportCheck::Pending(report) => adopting.then_some(report.session_mode),
            ReportCheck::Revert { mode, .. } => Some(mode),
        }
    }

    /// The window accompanying a pending model choice.
    pub fn selected_window(&self) -> Option<SafeInt<1>> {
        let scope = self.selection.as_ref()?;
        if scope.rolling_back {
            scope.prior.get()?.window
        } else {
            scope.larger_window
        }
    }

    /// An expired decision must never be retried as a provider refusal.
    pub fn expired() -> DomainError {
        DomainError::new(
            "The session settings changed.".to_owned(),
            RefusalCode::SessionChangeRefused,
        )
    }

    /// The selected model before the live provider resolves aliases.
    pub fn selected_model(&self) -> Option<&str> {
        let scope = self.selection.as_ref()?;
        if scope.rolling_back {
            Some(&scope.prior.get()?.model)
        } else {
            Some(scope.model.as_str())
        }
    }

    /// Refuses an action after the account, model or authorization changed.
    pub async fn verify(
        &self,
        account: &ProviderAccountId,
        model: &str,
    ) -> Result<(), DriverError> {
        if let Some(scope) = &self.selection
            && (&scope.account != account
                || scope.model.as_str() != model
                || (!scope.rolling_back && !(scope.current)().await))
        {
            return Err(Self::expired().into());
        }
        Ok(())
    }

    /// Refuses a report from a different process, or a superseded observation.
    pub fn verify_report(
        &self,
        process: Option<ProviderProcessIdentity>,
        latest: Option<(Option<PermissionLevel>, SessionMode)>,
        running: (Option<PermissionLevel>, SessionMode),
    ) -> Result<(), DriverError> {
        if let Some(scope) = &self.selection
            && scope.rolling_back
            && (scope.prior.get().map(|prior| prior.process) != process
                || running.0 != Some(scope.level)
                || latest.is_some())
        {
            return Err(Self::expired().into());
        }
        let valid = match self.report {
            None => true,
            Some(ReportCheck::Pending(report)) => {
                process == Some(report.process)
                    && latest == Some((report.level, report.session_mode))
            }
            Some(ReportCheck::Revert { adopted, .. }) => {
                process == Some(adopted.process)
                    && latest.is_none()
                    && running == (adopted.level, adopted.session_mode)
            }
        };
        if valid {
            Ok(())
        } else {
            Err(Self::expired().into())
        }
    }
}
