import {
  NOTIFICATION_KINDS,
  type NotificationKind,
  type NotificationKindSwitches,
} from "@ai-sidekicks/contracts/machine/settings";
import { WAITING_ON_YOU_WORDS } from "#renderer/lib/conversation-status.js";
import type { SettingsControl, SettingsControlWith } from "../../types.js";

const WEB_HEADING = "Send to a web address";
const EMAIL_HEADING = "Email me what I have not seen";
const COMPUTER_HEADING = "On this computer";

/** Keep the privacy disclosure alongside the current setup instruction or delivery summary. */
export function deliveryHint(line: string): string {
  return `${line} · no transcript text`;
}

/** Search targets for notification settings. */
export const NOTIFICATION_CONTROLS: Readonly<
  Record<
    | keyof NotificationKindSwitches
    | "appIconCount"
    | "notifyOutsideApp"
    | "webAddress"
    | "emailDigest"
    | "address"
    | "signingSecret"
    | "testMessage"
    | "sendTo"
    | "mailServer"
    | "port"
    | "userName"
    | "password"
    | "microsoft"
    | "testEmail"
    | "after",
    SettingsControl
  >
> = {
  appIconCount: {
    heading: COMPUTER_HEADING,
    id: "app-icon-count",
    label: "Show a count on the app icon",
  },
  notifyOutsideApp: {
    heading: COMPUTER_HEADING,
    id: "notify-outside-app",
    label: "Notify me outside the app",
    hint: "When the app is out of view · Notify steps also post while it’s visible",
  },
  waitingOnYou: {
    heading: COMPUTER_HEADING,
    id: "waiting-on-you",
    label: WAITING_ON_YOU_WORDS,
    hint: "A sidekick needs approval or an answer",
  },
  finished: {
    heading: COMPUTER_HEADING,
    id: "finished",
    label: "Finished",
    hint: "A session or workflow run finished",
  },
  failed: {
    heading: COMPUTER_HEADING,
    id: "failed",
    label: "Failed",
    hint: "A session or workflow run stopped on an error",
  },
  notifyStep: {
    heading: COMPUTER_HEADING,
    id: "notify-steps",
    label: "Notify steps",
    hint: "A workflow’s Notify step ran",
  },
  webAddress: {
    id: "web-address",
    label: WEB_HEADING,
    hint: deliveryHint("Send selected alerts to ntfy, Slack or another address"),
  },
  address: {
    id: "address",
    label: "Address",
    heading: WEB_HEADING,
    hint: "For ntfy, add ?template=yes&message={{.text}} to the address",
  },
  signingSecret: { id: "signing-secret", label: "Make a new secret", heading: "Signing secret" },
  testMessage: { id: "test-message", label: "Send a test message", heading: WEB_HEADING },
  emailDigest: {
    id: "email-digest",
    label: EMAIL_HEADING,
    hint: deliveryHint("At most one email per period for pending requests and unseen alerts"),
  },
  sendTo: { id: "send-to", label: "Send to", heading: EMAIL_HEADING },
  mailServer: { id: "mail-server", label: "Mail server", heading: EMAIL_HEADING },
  port: { id: "mail-port", label: "Port", heading: EMAIL_HEADING },
  userName: { id: "mail-user-name", label: "User name", heading: EMAIL_HEADING },
  password: {
    id: "mail-password",
    label: "Password",
    heading: EMAIL_HEADING,
    hint: "Outgoing mail password · use an app password for Gmail, iCloud or Yahoo",
  },
  microsoft: { id: "mail-microsoft", label: "Sign in with Microsoft", heading: EMAIL_HEADING },
  after: { id: "email-after", label: "After", heading: EMAIL_HEADING },
  testEmail: { id: "test-email", label: "Send a test email", heading: EMAIL_HEADING },
};

/** The browser owns only its own switches. Delivery addresses are machine settings. */
export const DEVICE_NOTIFICATION_KEYWORDS: readonly string[] = [
  "alerts",
  "toasts",
  "mute",
  "attention",
  "interruptions",
  "badges",
  "do not disturb",
];

/** The local switches in a browser belong to this device. */
export const DEVICE_HEADING = "On this device";
/** Only the device's own switches appear in browser search. */
export const WEB_NOTIFICATION_CONTROLS: readonly SettingsControl[] = (
  ["appIconCount", "notifyOutsideApp", ...NOTIFICATION_KINDS] as const
).map((field) => ({ ...NOTIFICATION_CONTROLS[field], heading: DEVICE_HEADING }));

/** The web address has a second set of delivery switches with the same visible names. */
export const WEB_MOMENTS: readonly (SettingsControlWith<"heading"> & {
  readonly kind: NotificationKind;
})[] = NOTIFICATION_KINDS.map((kind) => {
  const { id, label } = NOTIFICATION_CONTROLS[kind];
  return { kind, id: `web-${id}`, label, heading: WEB_HEADING };
});
