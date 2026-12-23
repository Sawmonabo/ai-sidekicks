import type { NotificationKindSwitches } from "@ai-sidekicks/contracts/machine/settings";
import type { SettingsControl } from "../../types.js";

/** Search targets for notification settings. */
export const NOTIFICATION_CONTROLS: Readonly<
  Record<
    | keyof NotificationKindSwitches
    | "appIconCount"
    | "notifyOutsideApp"
    | "webAddress"
    | "emailDigest"
    | "after",
    SettingsControl
  >
> = {
  appIconCount: { id: "app-icon-count", label: "Show a count on the app icon" },
  notifyOutsideApp: {
    id: "notify-outside-app",
    label: "Notify me outside the app",
    hint: "Posted while the app is not in front; a workflow's Notify step posts either way.",
  },
  waitingOnYou: {
    id: "waiting-on-you",
    label: "Waiting on you",
    hint: "A sidekick is waiting for an approval or an answer.",
  },
  finished: {
    id: "finished",
    label: "Finished",
    hint: "A session or a workflow run finished.",
  },
  failed: {
    id: "failed",
    label: "Failed",
    hint: "A session or a workflow run stopped on an error.",
  },
  notifyStep: {
    id: "notify-steps",
    label: "Notify steps",
    hint: "A workflow's Notify step ran.",
  },
  webAddress: {
    id: "web-address",
    label: "Send to a web address",
    hint:
      "Each moment of the kinds below goes to an address you own, such as an ntfy topic or " +
      "a Slack channel. It names the session and its state, never what was said.",
  },
  emailDigest: {
    id: "email-digest",
    label: "Email me what I have not seen",
    hint:
      "At most one email in each period, listing what waits on you and what finished or failed " +
      "that you have not opened. It names each session and its state, never what was said.",
  },
  after: { id: "email-after", label: "After" },
};

/** The banner and web address each have their own switches, in the same order. */
export const MOMENT_KINDS: readonly (keyof NotificationKindSwitches)[] = [
  "waitingOnYou",
  "finished",
  "failed",
  "notifyStep",
];
