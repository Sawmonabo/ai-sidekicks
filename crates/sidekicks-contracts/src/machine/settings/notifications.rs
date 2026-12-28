//! Change one notification setting without replacing another window's choices.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::VariantArray;

use super::{
    EMAIL_ADDRESS_MAX_LEN, EmailAddress, EmailDigestPeriod, EmailDigestSettings,
    MAIL_SERVER_MAX_LEN, NotificationKindSwitches,
};
use crate::wire::integer::Port;
use crate::wire::text::FreeFormText;
use crate::wire::{NullableSchema, nullable};

/// Which of a channel's switches the person changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema, VariantArray)]
#[serde(rename_all = "camelCase")]
pub enum NotificationKind {
    /// A request for a decision.
    WaitingOnYou,
    /// Work finished.
    Finished,
    /// Work failed.
    Failed,
    /// A workflow notification.
    NotifyStep,
}

impl NotificationKindSwitches {
    /// Changes just this kind on the selected channel.
    pub fn set(&mut self, kind: NotificationKind, value: bool) {
        match kind {
            NotificationKind::WaitingOnYou => self.waiting_on_you = value,
            NotificationKind::Finished => self.finished = value,
            NotificationKind::Failed => self.failed = value,
            NotificationKind::NotifyStep => self.notify_step = value,
        }
    }
}

impl EmailDigestSettings {
    /// Whether the recipient and transport choices still match those reviewed.
    pub fn same_mailbox(&self, other: &Self) -> bool {
        self.send_to == other.send_to
            && self.mail_server == other.mail_server
            && self.port == other.port
            && self.user_name == other.user_name
    }
}

/// One delivery setting bound to the reviewed mailbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "field", rename_all = "camelCase", deny_unknown_fields)]
pub enum MailboxChange {
    /// Start or stop automatic delivery to this mailbox.
    EmailDigest {
        /// Whether to send automatic digests of eligible alerts.
        value: bool,
    },
    /// The recipient or no address.
    SendTo {
        /// The recipient's email address, or `null` to clear it.
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<EmailAddress>")]
        value: Option<EmailAddress>,
    },
    /// The custom server when no directory entry applies.
    MailServer {
        /// The outgoing server's host name, or `null` to clear it.
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<FreeFormText<MAIL_SERVER_MAX_LEN>>")]
        value: Option<FreeFormText<MAIL_SERVER_MAX_LEN>>,
    },
    /// The port override or the default.
    Port {
        /// The custom server's port, or `null` to use port 587.
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<Port>")]
        value: Option<Port>,
    },
    /// The account name or the recipient by default.
    UserName {
        /// The mail server login, or `null` to use the recipient's address.
        #[serde(deserialize_with = "nullable")]
        #[schemars(with = "NullableSchema<FreeFormText<EMAIL_ADDRESS_MAX_LEN>>")]
        value: Option<FreeFormText<EMAIL_ADDRESS_MAX_LEN>>,
    },
}

/// One edit interpreted against the latest machine settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "field", rename_all = "camelCase", deny_unknown_fields)]
pub enum NotificationSettingsChange {
    /// The application icon's count.
    AppIconCount {
        /// Whether the app icon shows how many items still need action.
        value: bool,
    },
    /// Allow system notifications.
    NotifyOutsideApp {
        /// Whether to show system notifications for the selected kinds of alerts.
        value: bool,
    },
    /// One kind of system notification.
    Banner {
        /// The kind of alert whose system notification setting changes.
        kind: NotificationKind,
        /// Whether this kind can trigger a system notification.
        value: bool,
    },
    /// Allow delivery to a web address.
    WebAddress {
        /// Whether to send selected alerts to the saved web address.
        value: bool,
    },
    /// One kind to send to the web address.
    WebKind {
        /// The kind of alert whose web delivery setting changes.
        kind: NotificationKind,
        /// Whether to include this kind when web delivery is enabled.
        value: bool,
    },
    /// The shortest interval between digest emails.
    After {
        /// The delay from the oldest eligible alert or the last attempt, whichever is later.
        value: EmailDigestPeriod,
    },
    /// The mailbox selection that was visible when editing a field.
    Mailbox {
        /// The recipient, server, port and user name that must still match before the edit.
        expected: EmailDigestSettings,
        /// The edit to apply if the mailbox still matches.
        change: MailboxChange,
    },
}
