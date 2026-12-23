import { useEffect } from "react";
import type { AttentionMailSignInReason } from "@ai-sidekicks/contracts/attention";
import { DAEMON_SCOPE_SENTINEL_SESSION_ID } from "@ai-sidekicks/contracts/event/envelope";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import type { EventCursor, SessionId } from "@ai-sidekicks/contracts/session/id";
import type { SessionStreamFrame } from "@ai-sidekicks/contracts/session/methods";

import { SESSION_EVENT_STREAM } from "#shared/daemon/streams.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

const COMPLETION = "attention.mailAccount.signIn.completed" satisfies SessionEventType;

/** The browser handoff and its completion belong to the address the person signed in for. */
export function useMailAccount(
  sendTo: string,
  refresh: () => void,
  onSignOut: (() => void) | undefined,
) {
  const bridge = usePlatformBridge();
  const refreshRef = useLatestRef(refresh);
  const { value, publish } = useSubjectScopedState<Attempt>(bridge, sendTo, () => ({}));
  const { afterCursor } = value;

  // The service takes the cursor after settling the preceding attempt. Read from there even
  // when the browser returned before the window opened this stream.
  useEffect(() => {
    if (afterCursor === undefined) {
      return;
    }
    function updatePending(change: (current: Attempt) => Attempt): void {
      publish((current) => (current.afterCursor === afterCursor ? change(current) : current));
    }
    return openReopeningSubscription<SessionStreamFrame>({
      signal: bridge.transportReconnect,
      subject: SESSION_EVENT_STREAM,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, end) =>
        bridge.daemon.subscribe(
          SESSION_EVENT_STREAM,
          { sessionId: DAEMON_SCOPE_SENTINEL_SESSION_ID as SessionId, afterCursor },
          deliver,
          end,
        ),
      onFrame: (frame) => {
        if (frame.kind === "behind") {
          updatePending(() => ({}));
          refreshRef.current();
          return;
        }
        const completion = frame.changes.find(({ event }) => event.type === COMPLETION);
        if (completion !== undefined) {
          const reason = completion.event.payload["reason"] as
            | AttentionMailSignInReason
            | undefined;
          updatePending(() => ({ failure: failureWords(reason, sendTo) }));
          refreshRef.current();
        }
      },
      onReopened: () => refreshRef.current(),
      onReopenRefusal: (refusal) => {
        updatePending((current) => ({ ...current, streamFailure: refusal?.detail }));
      },
    });
  }, [afterCursor, bridge, publish, refreshRef, sendTo]);

  async function start(): Promise<void> {
    publish({ isBusy: true });
    const reply = await callDaemon(bridge, "attention.mailAccount.signIn", {});
    if (reply.status === "refused") {
      publish({ failure: reply.refusal.detail });
      return;
    }
    const { authorizationUrl, afterCursor: openedAt } = reply.value;
    publish({ afterCursor: openedAt, isBusy: true });
    try {
      await bridge.native.openExternal(authorizationUrl);
      publish((current) =>
        current.afterCursor === openedAt ? { ...current, isBusy: false } : current,
      );
    } catch {
      publish((current) =>
        current.afterCursor === openedAt
          ? { ...current, isBusy: false, browserAddress: authorizationUrl }
          : current,
      );
    }
  }

  async function signOut(): Promise<void> {
    publish({ isBusy: true });
    const reply = await callDaemon(bridge, "attention.mailAccount.signOut", {});
    if (reply.status === "refused") {
      publish({ failure: reply.refusal.detail });
    } else {
      publish({});
      if (afterCursor === undefined) {
        onSignOut?.();
      }
    }
    refresh();
  }

  return { ...value, start, signOut };
}

interface Attempt {
  readonly isBusy?: boolean;
  readonly afterCursor?: EventCursor;
  readonly browserAddress?: string;
  readonly failure?: string | undefined;
  readonly streamFailure?: string | undefined;
}

function failureWords(reason: AttentionMailSignInReason | undefined, sendTo: string) {
  switch (reason) {
    case undefined:
    case "canceled":
      return undefined;
    case "expired":
      return "The sign-in page expired.";
    case "differentAccount":
      return `Sign in with the account for ${sendTo}.`;
    case "locked":
      return "The keychain is locked.";
    case "unavailable":
      return "The keychain could not be opened.";
    case "failed":
      return "Couldn't sign in with Microsoft.";
  }
}
