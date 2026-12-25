//! Keep one daily copy within each of the last seven local dates and one
//! weekly copy within each of the last four ISO weeks. Empty periods count.
//! The just-published generation wins its day even if the clock moved back.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Span, Timestamp};
use sidekicks_recovery::database_file::newest_backup::BackupOrder;

/// How many days keep their newest backup.
const DAILY_BACKUPS_KEPT: usize = 7;

/// How many weeks keep their earliest day's backup.
const WEEKLY_BACKUPS_KEPT: usize = 4;

/// One backup in the folder: its folder and when its manifest says it was taken.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BackupGeneration {
    /// The backup's folder.
    pub(crate) folder: PathBuf,
    /// When it was taken and which copy breaks a tie.
    pub(crate) order: BackupOrder,
}

/// Select expired generations and superseded copies. When clocks disagree,
/// reserve a daily slot for `published` before considering other timestamps.
pub(crate) fn backups_to_prune(
    backups: &[BackupGeneration],
    published: &BackupGeneration,
    now: Timestamp,
    time_zone: &TimeZone,
) -> Vec<PathBuf> {
    let protected = published.order.taken_at.to_zoned(time_zone.clone()).date();
    let today = now.to_zoned(time_zone.clone()).date();
    let first_day = today
        .checked_sub(Span::new().days(i64::try_from(DAILY_BACKUPS_KEPT - 1).expect("days fit")))
        .unwrap_or(Date::MIN);
    let first_week = today
        .checked_sub(Span::new().weeks(i64::try_from(WEEKLY_BACKUPS_KEPT - 1).expect("weeks fit")))
        .unwrap_or(Date::MIN)
        .iso_week_date();
    // Each day's newest backup, by day.
    let mut dailies: BTreeMap<Date, &BackupGeneration> = BTreeMap::new();
    for backup in backups {
        let day = backup.order.taken_at.to_zoned(time_zone.clone()).date();
        if day > today {
            continue;
        }
        dailies
            .entry(day)
            .and_modify(|daily| {
                if backup.order > daily.order {
                    *daily = backup;
                }
            })
            .or_insert(backup);
    }
    if protected <= today {
        dailies.insert(protected, published);
    }
    // The first day present in each eligible week wins the weekly slot.
    let mut weeklies = BTreeMap::new();
    for (day, daily) in &dailies {
        let week = day.iso_week_date();
        let key = (week.year(), week.week());
        if key >= (first_week.year(), first_week.week()) {
            weeklies.entry(key).or_insert(*daily);
        }
    }
    // Keep the verified publication even outside the window. A clock change
    // must not give a future-dated earlier copy unlimited retention.
    let days = dailies
        .range(first_day..=today)
        .rev()
        .filter(|(day, _)| **day != protected)
        .take(DAILY_BACKUPS_KEPT - 1);
    let weeks = weeklies.iter().rev().take(WEEKLY_BACKUPS_KEPT);
    let kept: HashSet<&PathBuf> = days
        .map(|(_, daily)| &daily.folder)
        .chain(weeks.map(|(_, weekly)| &weekly.folder))
        .chain(std::iter::once(&published.folder))
        .collect();
    backups
        .iter()
        .filter(|backup| !kept.contains(&backup.folder))
        .map(|backup| backup.folder.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use jiff::Timestamp;
    use jiff::tz::TimeZone;
    use sidekicks_recovery::database_file::newest_backup::BackupOrder;

    use super::{BackupGeneration, backups_to_prune};

    fn backup(taken_at: &str) -> BackupGeneration {
        BackupGeneration {
            folder: PathBuf::from(taken_at),
            order: BackupOrder {
                taken_at: taken_at
                    .parse::<Timestamp>()
                    .expect("the test's instant reads"),
                id: taken_at.to_owned(),
            },
        }
    }

    fn pruned(backups: &[BackupGeneration]) -> Vec<String> {
        let published = backups
            .iter()
            .max_by_key(|backup| &backup.order)
            .expect("the run published a backup");
        let now = published.order.taken_at;
        let mut pruned: Vec<String> = backups_to_prune(backups, published, now, &TimeZone::UTC)
            .into_iter()
            .map(|folder| folder.display().to_string())
            .collect();
        pruned.sort();
        pruned
    }

    // Nine dailies from Monday the 5th to Tuesday the 13th keep the newest seven and both weeks'
    // Mondays, so only Tuesday the 6th goes; a day's older backup goes beside its newer one; a week
    // with no Monday keeps its earliest day. Killed by a weekly promoted from the week's newest
    // day, by a day keeping its oldest backup, and by a kept count off by one.
    #[test]
    fn nine_dailies_across_two_weeks_keep_the_newest_seven_and_each_monday() {
        let mut backups: Vec<BackupGeneration> = (5..=13)
            .map(|day| backup(&format!("2026-10-{day:02}T03:00:00Z")))
            .collect();
        backups.push(backup("2026-10-13T01:00:00Z"));

        assert_eq!(
            pruned(&backups),
            ["2026-10-06T03:00:00Z", "2026-10-13T01:00:00Z"]
        );

        // The week of the 28th of September holds Wednesday and Thursday only.
        let mut with_earlier_week = backups;
        with_earlier_week.push(backup("2026-09-30T03:00:00Z"));
        with_earlier_week.push(backup("2026-10-01T03:00:00Z"));

        assert_eq!(
            pruned(&with_earlier_week),
            [
                "2026-10-01T03:00:00Z",
                "2026-10-06T03:00:00Z",
                "2026-10-13T01:00:00Z"
            ]
        );
    }
}
