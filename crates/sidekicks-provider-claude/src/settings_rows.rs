//! Claude Code's account choices, shared command timeout and terminal plugin action.

use std::ops::RangeInclusive;
use std::time::Duration;

use futures::{FutureExt as _, future::BoxFuture};
use sidekicks_contracts::machine::settings::{ProviderRowValue, ProviderRowValues};
use sidekicks_contracts::place::Place;
use sidekicks_contracts::provider::declaration::{
    PROVIDER_DECLARATION_TEXT_MAX_LEN, ProviderActionPlaces, ProviderActionWords,
    ProviderChoiceOption, ProviderChoiceOptions, ProviderDeclarationId, ProviderDeclarationText,
    ProviderRow, ProviderSettingControl, ProviderValueText,
};
use sidekicks_contracts::provider::settings::ProviderPlaceReading;
use sidekicks_provider::driver::contract::error::DriverError;
use sidekicks_provider::driver::contract::settings::{
    AUTO_MEMORY_ROW_ID, ProviderAction, ProviderSettings, auto_memory_row,
};
use sidekicks_provider::driver::session_inspector::{AppliedAutoMemory, UpdateAutoMemoryParams};
use sidekicks_std::text_cut::cut_to_code_points;

use crate::lifecycle::ClaudeDriver;
use crate::session::answered_commands::{
    ClaudeAdvisorChoices, ClaudeCommandChoices, ClaudeOutputStyleDescriptions,
};
use crate::session::establishment::context::{
    CLAUDE_ADVISOR_ROW_ID, CLAUDE_OUTPUT_STYLE_ROW_ID, read_claude_row_choice, read_claude_row_text,
};

const COMMAND_TIMEOUT_ROW_ID: &str = "commandTimeoutHours";
const COMMAND_TIMEOUT_HOURS: RangeInclusive<u8> = 2..=168;

/// Compare session settings on resume. Launch defaults alone never displace a live process.
pub(crate) fn session_rows(
    rows: &ProviderRowValues,
) -> impl Iterator<Item = (&ProviderDeclarationId, &ProviderRowValue)> {
    rows.as_map()
        .iter()
        .filter(|(id, _)| !matches!(id.as_str(), COMMAND_TIMEOUT_ROW_ID | AUTO_MEMORY_ROW_ID))
}

/// The command timeout in hours, shared by every Claude Code account.
pub(crate) struct ClaudeCommandTimeout(u8);

impl ClaudeCommandTimeout {
    /// Settings and process launches use the same range and default for an unset row.
    pub(crate) fn read(rows: &ProviderRowValues) -> Self {
        let hours = read_claude_row_text(rows, COMMAND_TIMEOUT_ROW_ID)
            .and_then(|text| text.parse::<u8>().ok())
            .filter(|hours| COMMAND_TIMEOUT_HOURS.contains(hours))
            .unwrap_or(12);
        Self(hours)
    }

    /// The maximum to offer a new process when Claude Code has no explicit setting.
    pub(crate) fn maximum(&self) -> Duration {
        Duration::from_hours(u64::from(self.0))
    }

    fn row(&self) -> ProviderRow {
        let options = COMMAND_TIMEOUT_HOURS
            .map(|hours| ProviderChoiceOption {
                value: ProviderValueText::new(hours.to_string()).expect("a short hour count"),
                label: written_text(&format!("{hours} hours")),
                line: None,
                unavailable_reason: None,
            })
            .collect();
        compose_choice_row(
            COMMAND_TIMEOUT_ROW_ID,
            "Maximum command timeout",
            "Bash and PowerShell · All accounts · Explicit settings take precedence",
            Some(self.0.to_string()),
            None,
            ProviderChoiceOptions::new(options).expect("the hour choices fit a provider row"),
        )
    }
}

impl ProviderSettings for ClaudeDriver {
    fn read_rows<'a>(
        &'a self,
        app_values: ProviderRowValues,
        places: &'a [ProviderPlaceReading],
    ) -> BoxFuture<'a, Result<Vec<ProviderRow>, DriverError>> {
        async move {
            let timeout = ClaudeCommandTimeout::read(&app_values);
            let memory = auto_memory_row(&app_values);
            let mut rows = self.read_command_rows(app_values, places).await?;
            rows.push(memory);
            rows.push(timeout.row());
            rows.push(ProviderRow::Action {
                id: self.row_id(),
                is_terminal_plugin: true,
                label: written_text("Use Sidekicks in terminal Claude Code"),
                line: Some(written_text(concat!(
                    "Adds /sidekicks to Claude Code in a terminal. Turning it on installs the ",
                    "app's plugin through Claude Code's own commands; turning it off removes it.",
                ))),
                words: ProviderActionWords {
                    doing: written_text("Installing…"),
                    undoing: written_text("Removing…"),
                    do_failed: written_text("Couldn't install the plugin"),
                    undo_failed: written_text("Couldn't remove the plugin"),
                },
                places: ProviderActionPlaces::new(self.terminal_plugin.places(places))
                    .expect("the provider has at least one distinct command place"),
            });
            Ok(rows)
        }
        .boxed()
    }

    fn update_auto_memory(
        &self,
        params: UpdateAutoMemoryParams,
    ) -> BoxFuture<'_, Result<AppliedAutoMemory<'_>, DriverError>> {
        async move { self.update_auto_memory(&params).await }.boxed()
    }

    fn refresh_place_settings(
        &self,
        place: Option<Place>,
        command: Option<String>,
        _app_values: ProviderRowValues,
    ) -> BoxFuture<'_, Result<(), DriverError>> {
        self.terminal_plugin
            .refresh(&self.sources, place, command)
            .boxed()
    }

    fn terminal_plugin(&self) -> Option<&dyn ProviderAction> {
        Some(self)
    }
}

/// The line under the `Output style` row.
const OUTPUT_STYLE_LINE: &str = concat!(
    "Applies to sessions started later. ",
    "A session already running changes its own style from its composer."
);

/// The line under the `Advisor` row.
const ADVISOR_LINE: &str = concat!(
    "Applies to sessions started later. ",
    "A session already running changes its own advisor from its composer."
);

/// The words of the advisor choice's none.
const NO_ADVISOR_LABEL: &str = "No advisor";

/// These choices come from the signed-in account. Keep the settings visible before sign-in.
pub(crate) fn compose_claude_sign_in_rows() -> Vec<ProviderRow> {
    vec![
        compose_status_row(
            CLAUDE_OUTPUT_STYLE_ROW_ID,
            "Output style",
            "Sign in to Claude Code to choose an output style.",
        ),
        compose_status_row(
            CLAUDE_ADVISOR_ROW_ID,
            "Advisor",
            "Sign in to Claude Code to choose an advisor.",
        ),
    ]
}

/// The installed build's choices with the app's picks in `app_values`, else Claude Code's
/// merged values. An unreadable build leaves a status on each row.
pub(crate) fn compose_claude_rows(
    offers: Result<ClaudeCommandChoices, String>,
    app_values: &ProviderRowValues,
) -> Vec<ProviderRow> {
    let offers = match offers {
        Ok(offers) => offers,
        Err(unread) => {
            let line = format!(
                "Couldn't read Claude Code's choices · {unread} · Check the command again to retry."
            );
            return vec![
                compose_status_row(CLAUDE_OUTPUT_STYLE_ROW_ID, "Output style", &line),
                compose_status_row(CLAUDE_ADVISOR_ROW_ID, "Advisor", &line),
            ];
        }
    };
    let output_style = read_claude_row_text(app_values, CLAUDE_OUTPUT_STYLE_ROW_ID)
        .or(offers.effective_output_style);
    let advisor = read_claude_row_choice(app_values, CLAUDE_ADVISOR_ROW_ID)
        .unwrap_or(offers.effective_advisor_model);
    let style_options = offers.output_style_names.iter().filter_map(|style| {
        let line = match &offers.output_styles {
            ClaudeOutputStyleDescriptions::Listed(described) => described.get(style),
            ClaudeOutputStyleDescriptions::Unlisted { .. } => None,
        };
        compose_option(style, line.map(String::as_str))
    });
    let style_row = match ProviderChoiceOptions::new(style_options.collect()) {
        Some(options) => compose_choice_row(
            CLAUDE_OUTPUT_STYLE_ROW_ID,
            "Output style",
            OUTPUT_STYLE_LINE,
            output_style,
            None,
            options,
        ),
        None => compose_status_row(
            CLAUDE_OUTPUT_STYLE_ROW_ID,
            "Output style",
            "This Claude Code build names no output styles.",
        ),
    };
    let advisor_row = match &offers.advisor {
        ClaudeAdvisorChoices::Listed(advisors) => {
            match ProviderChoiceOptions::new(
                advisors
                    .iter()
                    .filter_map(|advisor| compose_option(advisor, None))
                    .collect(),
            ) {
                Some(options) => compose_choice_row(
                    CLAUDE_ADVISOR_ROW_ID,
                    "Advisor",
                    ADVISOR_LINE,
                    advisor,
                    Some(NO_ADVISOR_LABEL),
                    options,
                ),
                None => compose_status_row(
                    CLAUDE_ADVISOR_ROW_ID,
                    "Advisor",
                    "Claude Code offers no advisor.",
                ),
            }
        }
        ClaudeAdvisorChoices::Unoffered { line } | ClaudeAdvisorChoices::Unlisted { line } => {
            compose_status_row(CLAUDE_ADVISOR_ROW_ID, "Advisor", line)
        }
    };
    vec![style_row, advisor_row]
}

fn compose_choice_row(
    row_id: &str,
    label: &str,
    line: &str,
    value: Option<String>,
    none_label: Option<&str>,
    options: ProviderChoiceOptions,
) -> ProviderRow {
    ProviderRow::Setting {
        id: row_id_of(row_id),
        label: written_text(label),
        line: Some(written_text(line)),
        control: ProviderSettingControl::Choice {
            value: value.and_then(|value| ProviderValueText::new(value).ok()),
            none_label: none_label.map(written_text),
            options,
        },
    }
}

// A row whose text is the driver's own words or a line Claude Code printed, which reads as the
// driver's own where it is no text a declaration carries.
fn compose_status_row(row_id: &str, label: &str, text: &str) -> ProviderRow {
    ProviderRow::Status {
        id: row_id_of(row_id),
        label: written_text(label),
        line: None,
        text: printed_text(text).unwrap_or_else(|| written_text("Claude Code's line is not text.")),
    }
}

// One offered name, labeled as Claude Code's own lists name it; `None` for a name no value
// carries.
fn compose_option(value: &str, line: Option<&str>) -> Option<ProviderChoiceOption> {
    Some(ProviderChoiceOption {
        value: ProviderValueText::new(value.to_owned()).ok()?,
        label: printed_text(value)?,
        line: line.and_then(printed_text),
        unavailable_reason: None,
    })
}

/// Validates a static row identifier declared by the driver.
pub(crate) fn row_id_of(row_id: &str) -> ProviderDeclarationId {
    ProviderDeclarationId::new(row_id.to_owned()).expect("a row's id fits the id pattern")
}

// The driver's own words.
fn written_text(text: &str) -> ProviderDeclarationText {
    ProviderDeclarationText::new(text.to_owned()).expect("the driver's words are short text")
}

/// Text Claude Code printed, cut to a declaration's cap; `None` where it is blank or holds NUL.
pub(crate) fn printed_text(text: &str) -> Option<ProviderDeclarationText> {
    ProviderDeclarationText::new(
        cut_to_code_points(text, PROVIDER_DECLARATION_TEXT_MAX_LEN).to_owned(),
    )
    .ok()
}
