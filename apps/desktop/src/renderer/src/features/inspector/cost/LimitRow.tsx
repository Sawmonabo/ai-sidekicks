import type { PaneOpenRequests } from "#renderer/store/window/pane-open-requests.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useLayoutEffect, useRef, useState } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { MICROS_PER_DOLLAR } from "#renderer/lib/wire/figures.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { SessionLimit } from "./reading.js";

/** Edit the numeric bound in place. Clearing it restores the unlimited reading. */
export function LimitRow({
  limit,
  session,
  refresh,
  checkoutId,
  requests,
}: {
  readonly limit: SessionLimit;
  readonly session: SessionStore;
  readonly checkoutId: string;
  readonly requests: PaneOpenRequests;
  readonly refresh: () => void;
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const dollars = limit.kind === "spend";
  const initial =
    limit.value === null ? "" : String(limit.value / (dollars ? MICROS_PER_DOLLAR : 1));
  const [draft, setDraft] = useState<string>();
  const [error, setError] = useState<string>();
  const [saving, setSaving] = useState(false);
  const skipped = useRef(false);
  const sessionId = heldIdAsWireId<SessionId>(session.sessionId);

  const clock = useClock();
  const amount = useRef<HTMLInputElement>(null);
  useLayoutEffect(() => {
    const kind = limit.kind;
    if (kind === "steps") return;
    let pending: number | undefined;
    const focus = (): void => {
      if (pending !== undefined) return;
      pending = clock.scheduleFrame(() => {
        pending = undefined;
        if (!requests.takeLimit(sessionId, checkoutId, kind)) return;
        amount.current?.focus();
        amount.current?.select();
      });
    };
    focus();
    const unsubscribe = requests.onArrival((request) => {
      if (request.focusLimit === kind) focus();
    });
    return () => {
      unsubscribe();
      if (pending !== undefined) clock.cancel(pending);
    };
  }, [clock, sessionId, checkoutId, requests, limit.kind]);

  const save = async (): Promise<void> => {
    if (draft === undefined || saving) return;
    const text = draft.trim();
    const value =
      text === "" ? null : dollars ? Math.round(Number(text) * MICROS_PER_DOLLAR) : Number(text);
    if (
      value !== null &&
      (!Number.isSafeInteger(value) ||
        (dollars
          ? !/^(?:\d+(?:\.\d{0,6})?|\.\d{1,6})$/u.test(text)
          : !/^\d+$/u.test(text) || value < 1))
    ) {
      setError(
        dollars
          ? "Enter a dollar amount of zero or more with up to six decimal places"
          : "Enter a whole number of 1 or more",
      );
      return;
    }
    setError(undefined);
    if (value === limit.value) {
      setDraft(undefined);
      return;
    }
    setSaving(true);
    const answer =
      limit.kind === "steps"
        ? await callDaemon(bridge, "session.maxSteps.update", { sessionId, maxStepsPerTurn: value })
        : limit.kind === "tokens"
          ? await callDaemon(bridge, "session.tokensPerRun.update", {
              sessionId,
              tokensPerRun: value,
            })
          : await callDaemon(bridge, "session.spendLimit.update", {
              sessionId,
              spendLimitUsdMicros: value,
            });
    setSaving(false);
    if (answer.status === "refused") {
      setError(refusedActWords(`save ${limit.name.toLowerCase()}`, answer.refusal));
      return;
    }
    if (!("committedSpendUsdMicros" in answer.value))
      session.setMaxStepsPerTurn(answer.value.maxStepsPerTurn);
    else refresh();
    setDraft(undefined);
  };
  return (
    <div>
      <label className="meridian-cost__limit">
        {limit.name} ·
        <input
          ref={amount}
          className="meridian-cost__amount"
          aria-label={limit.name}
          disabled={saving}
          inputMode={dollars ? "decimal" : "numeric"}
          placeholder="Unlimited"
          value={draft ?? limit.label}
          onFocus={() => {
            skipped.current = false;
            setDraft(draft ?? initial);
          }}
          onChange={(event) => setDraft(event.currentTarget.value)}
          onKeyDown={(event) => {
            if (event.key === "Escape" || event.key === "Enter") {
              event.preventDefault();
              event.stopPropagation();
              skipped.current = event.key === "Escape";
              event.currentTarget.blur();
            }
          }}
          onBlur={() => {
            if (skipped.current) {
              setError(undefined);
              setDraft(undefined);
            } else void save();
          }}
        />
      </label>
      {error ? <AnnouncedLine element="div" words={error} politeness="assertive" /> : null}
    </div>
  );
}
