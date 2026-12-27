import type {
  AttentionDeliveryChannel,
  AttentionDeliveryOutcome,
} from "@ai-sidekicks/contracts/attention";
import { dateTimeFormatFor } from "#renderer/lib/intl-formatter-cache.js";
import { parseInstant } from "#renderer/lib/instant.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { formatCount, UNREADABLE_FIGURE } from "#renderer/lib/wire/figures.js";

/** The service's two keychain refusal causes have different remedies. */
export function keychainWords(cause: string | undefined): string {
  return cause === "locked" ? "The keychain is locked." : "The keychain could not be opened.";
}

/** No credential can be used after a recipient or server change without another review. */
export const MAILBOX_CHANGED = "Mailbox changed · review the address and server";

/** None of a delivery request or the receiving server's prose belongs in a refusal. */
export function refusalWords(refusal: ExtendedRefusal): string {
  switch (refusal.code) {
    case "attention.webAddress.notAnAddress":
      return "Not a web address.";
    case "attention.delivery.storeUnavailable":
      return keychainWords(refusal.cause);
    case "attention.delivery.notConfigured":
      return refusal.cause === "mailboxChanged"
        ? MAILBOX_CHANGED
        : "Finish setting up this delivery first.";
    default:
      return "The background service could not complete this request.";
  }
}

/** A test describes only that attempt. Automatic delivery keeps a separate status line. */
export function outcomeWords(
  outcome: AttentionDeliveryOutcome | null,
  channel: AttentionDeliveryChannel,
  microsoft: boolean,
  locale: string,
  test: boolean,
): string {
  if (outcome === null) return "Nothing sent yet.";
  const instant = parseInstant(outcome.at);
  const time =
    instant.kind === "malformed"
      ? UNREADABLE_FIGURE
      : dateTimeFormatFor("clockMinute", locale).format(instant.epochMilliseconds);
  const web = channel === "webAddress";
  if (outcome.result === "delivered") {
    if (test) {
      return web ? `Sent. The address answered ${outcome.httpStatus}.` : `Sent at ${time}.`;
    }
    const date =
      instant.kind === "malformed"
        ? UNREADABLE_FIGURE
        : dateTimeFormatFor("monthDay", locale).format(instant.epochMilliseconds);
    return `Last sent ${date} at ${time}.`;
  }
  const reason = failureReason(outcome, web, microsoft);
  if (test) {
    return outcome.result === "storeUnavailable"
      ? `Nothing was sent: ${reason}`
      : reason.charAt(0).toUpperCase() + reason.slice(1);
  }
  const lost = outcome.undelivered;
  const count =
    !web || lost === 0
      ? ""
      : lost === 1
        ? " 1 message was not delivered."
        : ` ${formatCount(lost)} messages were not delivered.`;
  return `${web ? "Not delivered" : "Not sent"} at ${time}: ${reason}${count}`;
}

function failureReason(
  outcome: AttentionDeliveryOutcome,
  web: boolean,
  microsoft: boolean,
): string {
  const smtp = outcome.smtpCode === undefined ? "" : ` (SMTP ${outcome.smtpCode})`;
  switch (outcome.result) {
    case "storeUnavailable":
      switch (outcome.cause) {
        case "locked":
          return "the keychain is locked.";
        case "secretMissing":
          return "the signing secret is missing. Make a new secret.";
        case "secretDamaged":
          return "the signing secret is damaged. Make a new secret.";
        default:
          return web ? "the keychain could not be opened." : "secrets cannot be used right now.";
      }
    case "signInRefused":
      return microsoft && outcome.smtpCode === undefined
        ? "the mail server refused the sign-in. Your organization may have turned off sending from other apps."
        : `the mail server refused the sign-in${smtp}. For Gmail and iCloud, use an app password.`;
    case "notEncrypted":
      return `the mail server would not encrypt the connection${smtp}, so nothing was sent.`;
    case "refused":
      if (web) return `the address answered ${outcome.httpStatus}.`;
      return outcome.stage === "address"
        ? `the mail server would not take email from this address${smtp}.`
        : `the mail server refused the message${smtp}.`;
    case "timedOut":
      return web ? "the address did not answer in 15 seconds." : "the mail server did not answer.";
    case "unreachable":
      return web ? "the address could not be reached." : "the mail server did not answer.";
    case "delivered":
      throw new Error("A delivery has no failure reason.");
  }
}
