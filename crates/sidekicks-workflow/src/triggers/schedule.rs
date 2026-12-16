//! The library description and the timer use the same schedule and time zone.

use croner::{
    Cron,
    parser::{CronParser, Seconds, Year},
};
use jiff::{Timestamp, ToSpan as _, tz::TimeZone};
use serde::Deserialize;
use sidekicks_contracts::wire::instant::WireInstant;
use sidekicks_contracts::wire::record::JsonRecord;
use sidekicks_contracts::wire::text::NonEmptyText;
use sidekicks_contracts::workflow::definition::methods::WorkflowDefinitionSchedule;

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
struct Options {
    mode: Mode,
    cron: String,
    every: Option<u32>,
    unit: Unit,
    time_zone: String,
    missed_fire: MissedFire,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Mode {
    #[default]
    Cron,
    Every,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Unit {
    Minutes,
    #[default]
    Hours,
    Days,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
enum MissedFire {
    #[default]
    Skip,
    CatchUpOnce,
}

enum Frequency {
    Cron(Box<Cron>),
    Minutes(i64),
    Days(i64),
}

/// One schedule parsed when its definition is armed.
pub(super) struct Schedule {
    expression: String,
    zone: TimeZone,
    frequency: Frequency,
    pub(super) catch_up: bool,
}

/// A saved schedule turned off by the authoring tool retains the rest of its settings.
pub(super) fn is_off(params: &JsonRecord) -> bool {
    params
        .as_map()
        .get("mode")
        .is_some_and(|value| value.0 == "off")
}

/// Describes a saved schedule even while it is disarmed.
pub(crate) fn describe(
    params: &JsonRecord,
    next_fire_at: Option<WireInstant>,
) -> Option<WorkflowDefinitionSchedule> {
    let schedule = Schedule::read(params).ok()?;
    Some(WorkflowDefinitionSchedule {
        expression: NonEmptyText::new(schedule.expression)?,
        time_zone: NonEmptyText::new(schedule.zone.iana_name().unwrap_or("Local").to_owned())?,
        next_fire_at,
    })
}

impl Schedule {
    /// Accepts six cron fields, seconds first, or a positive whole interval.
    pub(super) fn read(params: &JsonRecord) -> Result<Self, String> {
        let options: Options = super::parameters(params)?;
        let zone = match options.time_zone.trim() {
            "" => TimeZone::system(),
            name => TimeZone::get(name).map_err(|error| error.to_string())?,
        };
        let (expression, frequency) = match options.mode {
            Mode::Cron => {
                let cron = CronParser::builder()
                    .seconds(Seconds::Required)
                    .year(Year::Disallowed)
                    .build()
                    .parse(&options.cron)
                    .map_err(|error| error.to_string())?;
                (options.cron, Frequency::Cron(Box::new(cron)))
            }
            Mode::Every => {
                let every = i64::from(options.every.unwrap_or(2));
                if every == 0 {
                    return Err("Every must be at least 1.".into());
                }
                let (unit, frequency) = match options.unit {
                    Unit::Minutes => ("minute", Frequency::Minutes(every)),
                    Unit::Hours => ("hour", Frequency::Minutes(every * 60)),
                    Unit::Days => ("day", Frequency::Days(every)),
                };
                let plural = if every == 1 { "" } else { "s" };
                (format!("Every {every} {unit}{plural}"), frequency)
            }
        };
        Ok(Self {
            expression,
            zone,
            frequency,
            catch_up: matches!(options.missed_fire, MissedFire::CatchUpOnce),
        })
    }

    /// Advances from the saved occurrence without walking each missed interval. Days keep local
    /// wall time over a clock change, while minutes and hours measure elapsed time.
    pub(super) fn next(&self, previous: Timestamp, now: Timestamp) -> Result<WireInstant, String> {
        let now = now.max(previous).to_zoned(self.zone.clone());
        let previous = previous.to_zoned(self.zone.clone());
        let range_error = || "The next fire is outside the calendar.".to_owned();
        let next = match &self.frequency {
            Frequency::Cron(cron) => cron
                .find_next_occurrence(&now, false)
                .map_err(|error| error.to_string())?,
            Frequency::Minutes(interval) => {
                let elapsed = now.duration_since(&previous).as_secs();
                let count = elapsed / (interval * 60) + 1;
                let span = jiff::Span::new()
                    .try_minutes(count * interval)
                    .map_err(|error| error.to_string())?;
                previous
                    .checked_add(span)
                    .map_err(|error| error.to_string())?
            }
            Frequency::Days(interval) => {
                let dates = now.date().duration_since(previous.date()).as_secs() / 86_400;
                let days = dates / interval * interval;
                let candidate = previous
                    .checked_add(days.days())
                    .map_err(|error| error.to_string())?;
                if candidate > now {
                    candidate
                } else {
                    let span = jiff::Span::new()
                        .try_days(days + interval)
                        .map_err(|error| error.to_string())?;
                    previous
                        .checked_add(span)
                        .map_err(|error| error.to_string())?
                }
            }
        };
        WireInstant::from_timestamp(next.timestamp()).ok_or_else(range_error)
    }
}
