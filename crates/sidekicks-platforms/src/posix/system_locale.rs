//! The person's locale on macOS and Linux, read from the environment in the order POSIX gives it
//! (`LC_ALL`, then the category's own variable, then `LANG`, the first that is set and not empty)
//! without calling `setlocale`; `C`, `POSIX` and a value ICU cannot read are the POSIX locale. When
//! none of the three is set, macOS answers the Region setting the person chose, which a program
//! the system starts sees with no `LANG`, and Linux the POSIX locale. The hour field is the one the
//! locale's CLDR time pattern names. Linux follows the environment fixed at process start.
//! Reading the Mac's Region preferences can block while the system refreshes them.

use std::ffi::OsString;
use std::io;

use icu_datetime::NoCalendarFormatter;
use icu_datetime::fieldsets::T;
use icu_datetime::input::Time;
use icu_locale_core::Locale;
use icu_locale_core::preferences::extensions::unicode::keywords::HourCycle;

use crate::system_locale::{HourField, LocaleCategory, hour_field_in_pattern};

/// What the environment names for one category of the person's settings.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EnvironmentLocale {
    /// A locale ICU reads.
    Named(Locale),
    /// `C`, `POSIX` or a value ICU cannot read: the POSIX locale.
    Posix,
    /// None of `LC_ALL`, the category's variable and `LANG` is set and not empty.
    Unset,
}

/// The person's locale for `category`; `None` for the POSIX locale, whose numbers are plain
/// digits.
pub fn system_locale(category: LocaleCategory) -> Option<Locale> {
    match environment_locale(|name| std::env::var_os(name), category) {
        EnvironmentLocale::Named(locale) => Some(locale),
        EnvironmentLocale::Posix => None,
        #[cfg(target_os = "macos")]
        EnvironmentLocale::Unset => crate::macos::system_locale::region_locale(),
        #[cfg(target_os = "linux")]
        EnvironmentLocale::Unset => None,
    }
}

/// How the person's times write the hour: as the CLDR time pattern of their `Time` locale does,
/// and on the padded 24-hour clock for the POSIX locale. Fails when the locale's time pattern
/// cannot be loaded or names no hour.
pub fn system_hour_field() -> io::Result<HourField> {
    match environment_locale(|name| std::env::var_os(name), LocaleCategory::Time) {
        EnvironmentLocale::Named(locale) => hour_field_of(Some(&locale)),
        EnvironmentLocale::Posix => hour_field_of(None),
        #[cfg(target_os = "macos")]
        EnvironmentLocale::Unset => crate::macos::system_locale::region_hour_field(),
        #[cfg(target_os = "linux")]
        EnvironmentLocale::Unset => hour_field_of(None),
    }
}

/// What the environment, read through `read_variable`, names for `category`.
pub(crate) fn environment_locale(
    read_variable: impl Fn(&str) -> Option<OsString>,
    category: LocaleCategory,
) -> EnvironmentLocale {
    let category_variable = match category {
        LocaleCategory::Number => "LC_NUMERIC",
        LocaleCategory::Time => "LC_TIME",
        LocaleCategory::Messages => "LC_MESSAGES",
    };
    let Some(value) = ["LC_ALL", category_variable, "LANG"]
        .into_iter()
        .find_map(|name| read_variable(name).filter(|value| !value.is_empty()))
    else {
        return EnvironmentLocale::Unset;
    };
    value
        .to_str()
        .filter(|name| !is_posix_locale_name(name))
        .and_then(locale_from_name)
        .map_or(EnvironmentLocale::Posix, EnvironmentLocale::Named)
}

/// The locale a POSIX or Core Foundation locale name gives (`language[_territory][.codeset]
/// [@modifier]`): the codeset and the modifier name no format, and ICU separates subtags with `-`;
/// `None` for a name ICU cannot read.
pub(crate) fn locale_from_name(name: &str) -> Option<Locale> {
    let tag = name.split(['.', '@']).next()?;
    Locale::try_from_str(&tag.replace('_', "-")).ok()
}

/// The hour field the CLDR time pattern of `locale` names, the padded 24-hour clock for the POSIX
/// locale (`None`).
pub(crate) fn hour_field_of(locale: Option<&Locale>) -> io::Result<HourField> {
    let Some(locale) = locale else {
        return Ok(HourField {
            cycle: HourCycle::H23,
            is_padded: true,
        });
    };
    let formatter =
        NoCalendarFormatter::try_new(locale.into(), T::hm()).map_err(io::Error::other)?;
    let noon = Time::try_new(12, 0, 0, 0).map_err(io::Error::other)?;
    let pattern = formatter.format(&noon).pattern().to_string();
    hour_field_in_pattern(&pattern).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("the time pattern {pattern:?} of {locale} names no hour"),
        )
    })
}

// Whether `name`, its codeset and modifier aside, selects the POSIX locale.
fn is_posix_locale_name(name: &str) -> bool {
    matches!(name.split(['.', '@']).next(), Some("C" | "POSIX"))
}
