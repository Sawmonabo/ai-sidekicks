import { useEffect, useId, useRef, useState } from "react";
import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import {
  SESSION_WEBHOOK_EVENT_LIMIT,
  type SessionWebhook,
  type SessionWebhookCreateRequest,
  type SessionWebhookCreateResponse,
  type SessionWebhookListResponse,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useWorkflowListener } from "#renderer/services/daemon/hooks/useWorkflowListener.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import "./SessionWebhooks.css";

/** Only the open inspector holds a token. Reconnecting retires even a pending reply. */
export function SessionWebhooks(props: WebhookProps): React.JSX.Element {
  const [open, setOpen] = useState(false);
  const [connection, setConnection] = useState(0);
  const { transportReconnect } = usePlatformBridge();
  useEffect(() => {
    if (open) return transportReconnect.subscribe(() => setConnection((current) => current + 1));
    return undefined;
  }, [open, transportReconnect]);
  return (
    <section className="meridian-session-webhooks">
      <button
        type="button"
        className="meridian-disclosure-trigger"
        aria-expanded={open}
        onClick={() => setOpen(!open)}
      >
        Incoming webhooks
      </button>
      {open ? <Subscriptions key={connection} {...props} /> : null}
    </section>
  );
}

interface WebhookProps {
  readonly session: SessionStore;
  readonly authorityKey: string;
  readonly sessionId: SessionId;
}

function fitsEventLimit(events: string[]): events is SessionWebhookCreateRequest["events"] {
  return events.length > 0 && events.length <= SESSION_WEBHOOK_EVENT_LIMIT;
}

function Subscriptions({ session, sessionId, authorityKey }: WebhookProps): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const locked = useConversationLock() !== undefined;
  const [issued, setIssued] = useState<SessionWebhookCreateResponse>();
  const [source, setSource] = useState("");
  const [names, setNames] = useState("");
  const eventHint = useId();
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [removing, setRemoving] = useState<SessionWebhook["subscriptionId"]>();
  const [revision, refreshListener] = useState(0);
  const { listener, refusal, retry } = useWorkflowListener(revision);
  // A create reply or a directory change can overtake a list already in flight.
  // Only a read begun after that change can show or retire the one-time token.
  const epoch = useRef(0);
  const [expected, setExpected] = useState(0);
  function invalidate(): void {
    epoch.current += 1;
    setExpected(epoch.current);
  }
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    authorityKey,
    () =>
      new PushDrivenRead<SessionWebhookListResponse & { epoch: number }>({
        origin: "session-webhooks",
        clock,
        shouldRetryFailedReads: true,
        read: async (signal) => {
          const started = epoch.current;
          const result = unwrapDaemonReply(
            await callDaemon(bridge, "session.webhooks.list", { sessionId }, { signal }),
          );
          return { ...result, epoch: started };
        },
        subscribe: (refresh) => {
          function changed(): void {
            invalidate();
            refresh();
          }
          const stopDirectory = sessionDirectoryFeeds.watchWebhooks(
            sessionDirectoryFeedFor(bridge),
            sessionId,
            changed,
          );
          const stopEvents = subscribeToSessionEventKinds(
            session,
            [
              "agent.providerBinding.changed",
              "agent.run.providerInitialized",
              "session.restore.completed",
            ],
            changed,
          );
          return () => {
            stopEvents();
            stopDirectory();
          };
        },
      }),
  );
  const latestRead = useLatestRef(read);
  const list =
    state.kind === "loaded" && state.value.sessionId === sessionId && state.value.epoch === expected
      ? state.value.subscriptions
      : undefined;
  const current =
    issued && list?.some((row) => row.available && deepEqual(row, issued.subscription));
  useEffect(() => {
    if (list === undefined || expected !== epoch.current) return;
    if (issued && !current) setIssued(undefined);
    if (removing && !list.some((row) => row.subscriptionId === removing)) setRemoving(undefined);
  }, [list, expected, issued, removing, current]);
  const events = names.split(",").map((name) => name.trim());
  const withinLimit = fitsEventLimit(events);
  const request =
    !busy && !locked && list && source.trim() && withinLimit && events.every(Boolean)
      ? { sessionId, source: source.trim(), events }
      : undefined;
  function refresh(): void {
    invalidate();
    latestRead.current.refresh("user-request");
    refreshListener((current) => current + 1);
  }
  async function create(): Promise<void> {
    if (!request || epoch.current !== expected) return;
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "session.webhooks.create", request);
    setBusy(false);
    refresh();
    if (reply.status === "refused") {
      setFailure(refusedActWords("add webhook", reply.refusal));
    } else if (reply.value.sessionId === sessionId) {
      setIssued(reply.value);
      setSource("");
      setNames("");
    }
  }
  async function revoke(subscriptionId: SessionWebhook["subscriptionId"]): Promise<void> {
    if (
      busy ||
      epoch.current !== expected ||
      !list?.some((row) => row.subscriptionId === subscriptionId)
    )
      return;
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "session.webhooks.revoke", {
      sessionId,
      subscriptionId,
    });
    setBusy(false);
    refresh();
    if (reply.status === "refused") {
      setFailure(refusedActWords("remove webhook", reply.refusal));
    } else {
      if (issued?.subscription.subscriptionId === subscriptionId) setIssued(undefined);
      setRemoving(undefined);
    }
  }
  return (
    <>
      <span>Only selected events can start a turn here</span>
      {refusal ? (
        <InlineRefusal
          code={refusal.code}
          detail={refusedActWords("load webhook status", refusal)}
          isQuiet
          onTryAgain={retry}
        />
      ) : listener && listener.state !== "listening" ? (
        <span>Port {listener.port} unavailable · Change it in Settings</span>
      ) : null}
      {state.kind === "failed" ? (
        <InlineRefusal
          code={state.refusal.code}
          detail={refusedActWords("load webhooks", state.refusal)}
          isQuiet
          attempt={state.refusal}
          onTryAgain={state.retryStanding === "spent" ? refresh : undefined}
        />
      ) : list ? (
        <ul className="meridian-inspector__list">
          {list.map(({ subscriptionId, source: label, events: chosen, available }) => (
            <li key={subscriptionId} className="meridian-session-webhooks__group">
              <strong>{label}</strong>
              <span>{chosen.join(", ")}</span>
              {!available ? (
                <span>Original account or conversation unavailable · Add a new webhook</span>
              ) : listener?.state === "listening" ? (
                <CopyValue
                  text={"http://127.0.0.1:" + listener.port + "/session-hooks/" + subscriptionId}
                  label="Copy address"
                />
              ) : null}
              {removing === subscriptionId ? (
                <>
                  <span>Remove webhook and cancel its waiting events?</span>
                  <div className="meridian-inspector__row">
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      disabled={busy}
                      onClick={() => setRemoving(undefined)}
                    >
                      Keep
                    </button>
                    <button
                      type="button"
                      className="meridian-clickable-word"
                      disabled={busy}
                      onClick={() => void revoke(subscriptionId)}
                    >
                      Remove webhook
                    </button>
                  </div>
                </>
              ) : (
                <button
                  type="button"
                  className="meridian-clickable-word"
                  aria-label={"Remove webhook for " + label}
                  disabled={busy}
                  onClick={() => setRemoving(subscriptionId)}
                >
                  Remove
                </button>
              )}
            </li>
          ))}
        </ul>
      ) : (
        <LoadingNotice clock={clock} title="Loading…" placement="block" />
      )}
      {issued && !current ? null : issued ? (
        <div className="meridian-session-webhooks__group">
          <strong>Bearer token for {issued.subscription.source}</strong>
          <span>Copy now · Shown only once</span>
          <CopyValue text={issued.token} label="Copy token" />
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={() => setIssued(undefined)}
          >
            Done
          </button>
        </div>
      ) : (
        <form
          className="meridian-session-webhooks__group"
          onSubmit={(event) => {
            event.preventDefault();
            void create();
          }}
        >
          <label>
            Source
            <input
              required
              value={source}
              disabled={busy || locked}
              onChange={(event) => setSource(event.currentTarget.value)}
            />
          </label>
          <label>
            Event names
            <input
              required
              value={names}
              aria-describedby={eventHint}
              aria-invalid={!withinLimit}
              disabled={busy || locked}
              onChange={(event) => setNames(event.currentTarget.value)}
            />
          </label>
          {withinLimit ? (
            <span id={eventHint}>Comma-separated · Case-sensitive</span>
          ) : (
            <AnnouncedLine
              element="span"
              id={eventHint}
              politeness="assertive"
              words={`Limit is ${formatCount(SESSION_WEBHOOK_EVENT_LIMIT)} event names`}
            />
          )}
          <button type="submit" disabled={!request} className="meridian-clickable-word">
            Add webhook
          </button>
        </form>
      )}
      {failure ? <AnnouncedLine element="div" politeness="assertive" words={failure} /> : null}
      <details>
        <summary>How to send events</summary>
        <div className="meridian-session-webhooks__group">
          <span>Busy or paused sessions wait before starting a turn</span>
          <span>Send a JSON POST from this computer or through a secure local relay</span>
          <span>
            Set <code>Authorization</code> to <code>Bearer</code>, a space and the token
          </span>
          <span>Keep the token out of the address and body</span>
          <span>
            Give each event a unique <code>Idempotency-Key</code> · Reuse the key and body for
            retries
          </span>
          <span>
            Include <code>event</code> and <code>body</code> as text · Match the event name exactly
          </span>
          <span>
            Optional <code>link</code> · Public HTTPS address
          </span>
        </div>
      </details>
    </>
  );
}

function CopyValue({
  text,
  label,
}: {
  readonly text: string;
  readonly label: string;
}): React.JSX.Element {
  const copy = useClipboardCopy({ text });
  return (
    <>
      <code dir="ltr">{text}</code>
      <CopyButton clipboardCopy={copy} label={label} look="action" />
    </>
  );
}
