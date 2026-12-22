import type { ReactNode } from "react";

import type { McpServerBindingRef } from "@ai-sidekicks/contracts/mcp/server";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import {
  listedSessionOf,
  type SessionDirectoryState,
} from "#renderer/store/session/directory/state.js";
import { SignInAddress } from "#renderer/features/settings/components/SignInAddress.js";
import { settleLineFor } from "../change-settle-words.js";
import { mcpLiveLegKeyOf } from "../live-leg-key.js";
import type { McpMutationOutcome } from "../mutation.js";
import { SessionName, sessionNameWords } from "./SessionName.js";

/**
 * What the last change to one control did, in place: `Sending…`, or the control's own in-flight
 * words, while it is on its way, once past the short delay; then one line for each grade the
 * service answered, saying when the change takes effect, and one line for each running session it
 * failed on, named as the session list names it; or, for a sign-in, that its page opened in the
 * browser. An added server draws no grade line, since its new row in the list shows it. A
 * reconnect's answer is the row's own state word, so it draws nothing here. Handed `onTryAgain`, a refusal draws as the
 * strip ending in `Try again`. A session the list does not name yet gets its line only once its
 * name arrives, so no placeholder is ever read out as a name.
 *
 * A partial outcome reads as one: a change can be saved and still miss one running session, and
 * a single verdict would leave that session on the old setting while the person believes it
 * moved. No grade, outcome value, error code or session id reaches the screen.
 */
export function MutationOutcomeLine(props: {
  readonly outcome: McpMutationOutcome;
  /** The service's sessions, which name a session the change failed on. */
  readonly sessionDirectory: SessionDirectoryState;
  /** The window's clock, which holds `Sending…` back for the short delay. */
  readonly clock: Clock;
  /** What the control reads while its change is on its way, `Sending…` unless given. */
  readonly sendingWords?: string;
  /** Sends the refused change again, drawing a refusal as the strip ending in `Try again`. */
  readonly onTryAgain?: (() => void) | undefined;
  /** The line a refusal reads, worded for the control's own act; the refusal's own unless given. */
  readonly refusalLineFor?: (
    refusal: ExtendedRefusal,
    binding: McpServerBindingRef,
  ) => Pick<Refusal, "code" | "detail">;
}): ReactNode {
  const { outcome, sessionDirectory, clock, onTryAgain, refusalLineFor } = props;
  if (outcome.kind === "idle") {
    return null;
  }
  if (outcome.kind === "sending") {
    return (
      <LoadingNotice clock={clock} placement="inline" title={props.sendingWords ?? "Sending…"} />
    );
  }
  if (outcome.kind === "refused") {
    const line = refusalLineFor?.(outcome.refusal, outcome.binding) ?? {
      code: "mcp-change-refused",
      detail: refusedActWords("save changes", outcome.refusal),
    };
    return <InlineRefusal {...line} attempt={outcome} onTryAgain={onTryAgain} />;
  }
  if (outcome.kind === "browserUnavailable") {
    return (
      <div className="meridian-mcp__add-actions">
        <AnnouncedLine element="span" words="Couldn't open the browser" politeness="assertive" />
        <SignInAddress address={outcome.address} />
      </div>
    );
  }
  if (outcome.kind === "signInPageOpened") {
    return (
      <div className="meridian-mcp__outcome">
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__state"
          words={SIGN_IN_PAGE_OPENED_WORDS}
          politeness="polite"
        />
      </div>
    );
  }
  const { settlement } = outcome;
  const failedResults = (settlement.liveResults ?? []).filter(
    (liveResult) => liveResult.outcome === "failed",
  );
  if (
    (outcome.kind === "serverSent" || !settlement.grades.length) &&
    !failedResults.length &&
    !settlement.reloadFailure
  ) {
    return null;
  }
  // Each line is said on its own, so a session the list names later adds only its own line.
  return (
    <div className="meridian-mcp__outcome">
      {(outcome.kind === "serverSent" ? [] : settlement.grades).map((grade) => (
        <AnnouncedLine
          key={grade}
          element="p"
          className="meridian-settings-page__state"
          words={settleLineFor(grade)}
          politeness="polite"
        />
      ))}
      {settlement.reloadFailure && (
        <InlineRefusal code="mcp-reload-failed" detail={settlement.reloadFailure} />
      )}
      {failedResults.map((liveResult) => (
        <FailedSessionLine
          key={mcpLiveLegKeyOf(liveResult)}
          entry={listedSessionOf(sessionDirectory, liveResult.sessionId)}
        />
      ))}
    </div>
  );
}

/**
 * One running session the change failed on, drawn only while the list names it. It stays mounted
 * while the list is lost, so a list restated in the same words is a re-read and says nothing; a
 * new settlement follows `Sending…`, which replaces the lines, so it mounts this one anew.
 */
function FailedSessionLine(props: { readonly entry: SessionListEntry | undefined }): ReactNode {
  const { entry } = props;
  useAnnounceWhenChanged(
    entry === undefined ? undefined : `${sessionNameWords(entry)} ${OLD_SETTING_WORDS}`,
    "polite",
  );
  return entry === undefined ? null : (
    <p className="meridian-settings-page__state">
      <SessionName entry={entry} /> {OLD_SETTING_WORDS}
    </p>
  );
}

/** What a sign-in whose page reached the browser settles with. */
const SIGN_IN_PAGE_OPENED_WORDS = "The sign-in for that server opened in the default browser";

/** What a running session the change could not reach reads after its name. */
const OLD_SETTING_WORDS = "is still running with the old setting";
