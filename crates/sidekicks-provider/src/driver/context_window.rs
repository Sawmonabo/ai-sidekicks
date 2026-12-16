//! The context window's arithmetic both drivers' readings share: a count as a share of the window,
//! and the headroom the bottom compaction stop keeps.

use sidekicks_contracts::provider::settings::CompactPercent;
use sidekicks_contracts::session::controls::methods::AutoCompactPercent;
use sidekicks_contracts::session::inspector::SessionCompactionBound;
use sidekicks_contracts::wire::number::Percent;

/// A provider default moves in five-point steps. A session can choose its exact stops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CompactionSetting {
    /// A percentage chosen in the provider's settings.
    Provider(CompactPercent),
    /// The session's choice and the default that its model's stops may move it back onto.
    Session {
        /// The requested point before any limit of the current model.
        selected: AutoCompactPercent,
        /// The provider setting, or its own compaction point when absent.
        default: Option<CompactPercent>,
    },
}

// Both contract scalars exclude non-finite values.
impl Eq for CompactionSetting {}

impl CompactionSetting {
    /// Resolve a session's own bound or its provider setting for an opening or a live change.
    pub fn for_session(
        default: Option<CompactPercent>,
        selected: Option<AutoCompactPercent>,
    ) -> Option<Self> {
        match selected {
            Some(selected) => Some(Self::Session { selected, default }),
            None => default.map(Self::Provider),
        }
    }

    /// The requested share before the session's stops are known.
    pub fn percent(self) -> f64 {
        match self {
            Self::Provider(value) => f64::from(value.get()),
            Self::Session { selected, .. } => selected.get(),
        }
    }

    /// The effective share, clamped to the session's reported stops. An unset value follows
    /// the provider's own compaction point.
    pub fn apply(setting: Option<Self>, bound: &mut SessionCompactionBound) {
        let top = bound.top_stop_percent;
        let bottom = bound.bottom_stop_percent.map_or(0.0, Percent::get);
        let clamped = |value: Self| {
            Percent::new(value.percent().clamp(bottom, top.get()))
                .expect("a share between two percentages is a percentage")
        };
        bound.bound_percent = setting.map_or(top, clamped);
        bound.session_override = match setting {
            Some(Self::Session { default, .. }) => {
                bound.bound_percent != default.map(Self::Provider).map_or(top, clamped)
            }
            Some(Self::Provider(_)) | None => false,
        };
    }
}

/// The share of the window the bottom stop keeps above the session's fixed start.
pub const BOTTOM_STOP_HEADROOM_PERCENT: f64 = 10.0;

/// `part` as a percent of `whole`, at most 100.
#[expect(
    clippy::cast_precision_loss,
    reason = "token counts stay far below 2^52, which an f64 holds exactly"
)]
pub fn share_percent(part: u64, whole: u64) -> f64 {
    (part as f64 * 100.0 / whole as f64).min(100.0)
}
