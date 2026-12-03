//! The person's locale as the system names it, for the one category of settings a reader asks
//! about, and how their times write the hour; each platform's module reads them.

use icu_locale_core::preferences::extensions::unicode::keywords::HourCycle;

/// The category of the person's settings a locale is read for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocaleCategory {
    /// How numbers are written: grouping and digits.
    Number,
    /// How times are written: the hour cycle among them.
    Time,
    /// The language of messages, which also sets how a list of names is ordered.
    Messages,
}

/// How the person's times write the hour: its cycle, and whether a one-digit hour takes a leading
/// zero (`03:00` rather than `3:00`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HourField {
    /// The hour cycle.
    pub cycle: HourCycle,
    /// Whether the hour is always two digits.
    pub is_padded: bool,
}

impl HourField {
    /// `hour` (0–23) and `minute` as the person's clock writes them: `14:05` on the 24-hour
    /// clock, `2:05 PM` on the 12-hour one and `0:05 PM` on its 0–11 form, the hour two digits
    /// when the field is padded (`03:00`).
    #[expect(
        clippy::wildcard_enum_match_arm,
        reason = "the hour cycle is an open union; a cycle added to it reads as the 12-hour clock"
    )]
    pub fn time_of_day(self, hour: i8, minute: i8) -> String {
        let (shown_hour, has_period) = match self.cycle {
            HourCycle::H23 | HourCycle::Clock24 => (hour, false),
            HourCycle::H11 => (hour % 12, true),
            _ => ((hour + 11) % 12 + 1, true),
        };
        let width = if self.is_padded { 2 } else { 1 };
        let period = match (has_period, hour < 12) {
            (false, _) => "",
            (true, true) => " AM",
            (true, false) => " PM",
        };
        format!("{shown_hour:0width$}:{minute:02}{period}")
    }
}

/// The hour field a time pattern names, quoted text skipped: `h` the 12-hour clock, `K` its 0–11
/// form, and `H` or `k` the 24-hour clock, the letters CLDR's patterns and Windows' time formats
/// share, padded when the letter is doubled; `None` for a pattern with no hour.
pub(crate) fn hour_field_in_pattern(pattern: &str) -> Option<HourField> {
    let mut is_quoted = false;
    let mut characters = pattern.chars().peekable();
    while let Some(character) = characters.next() {
        let cycle = match character {
            '\'' => {
                is_quoted = !is_quoted;
                continue;
            }
            _ if is_quoted => continue,
            'h' => HourCycle::H12,
            'K' => HourCycle::H11,
            'H' | 'k' => HourCycle::H23,
            _ => continue,
        };
        return Some(HourField {
            cycle,
            is_padded: characters.peek() == Some(&character),
        });
    }
    None
}
