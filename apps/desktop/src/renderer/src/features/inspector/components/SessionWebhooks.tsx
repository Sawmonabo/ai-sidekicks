import { useEffect, useState } from "react";
import type {
  SessionWebhook,
  SessionWebhookCreateResponse,
  SessionWebhookListResponse,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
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
  readonly sessionId: SessionId;
}

function Subscriptions({ session, sessionId }: WebhookProps): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const locked = useConversationLock() !== undefined;
  const [issued, setIssued] = useState<SessionWebhookCreateResponse>();
  const [source, setSource] = useState("");
  const [names, setNames] = useState("");
  const [busy, setBusy] = useState(false);
  const [failure, setFailure] = useState<string>();
  const [removing, setRemoving] = useState<SessionWebhook["subscriptionId"]>();
  const [revision, refreshListener] = useState(0);
  const { listener, refusal, retry } = useWorkflowListener(revision);
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    "session-webhooks",
    () =>
      new PushDrivenRead<SessionWebhookListResponse>({
        origin: "session-webhooks",
        clock,
        shouldRetryFailedReads: true,
        read: async (signal) =>
          unwrapDaemonReply(
            await callDaemon(bridge, "session.webhooks.list", { sessionId }, { signal }),
          ),
        subscribe: (refresh) =>
          subscribeToSessionEventKinds(
            session,
            [
              "agent.providerBinding.changed",
              "agent.run.providerInitialized",
              "session.restore.completed",
            ],
            refresh,
          ),
      }),
  );
  const list =
    state.kind === "loaded" && state.value.sessionId === sessionId
      ? state.value.subscriptions
      : undefined;
  const events = names.split(",").map((name) => name.trim());
  const ready = !busy && !locked && list && source.trim() && events.every(Boolean);
  function refresh(): void {
    read.refresh("user-request");
    refreshListener((current) => current + 1);
  }
  async function create(): Promise<void> {
    if (!ready) return;
    setBusy(true);
    setFailure(undefined);
    const reply = await callDaemon(bridge, "session.webhooks.create", {
      sessionId,
      source: source.trim(),
      events,
    });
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
    if (busy) return;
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
      <span>
        Only the event names you choose can start a turn in this conversation. A busy or paused
        session waits.
      </span>
      {refusal ? (
        <InlineRefusal
          code={refusal.code}
          detail={refusedActWords("load webhook status", refusal)}
          isQuiet
          onTryAgain={retry}
        />
      ) : listener && listener.state !== "listening" ? (
        <span>Port {listener.port} is unavailable. Change the port in Settings.</span>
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
                <span>
                  The original account or conversation is unavailable. Add a new webhook to use the
                  current one.
                </span>
              ) : listener?.state === "listening" ? (
                <CopyValue
                  text={"http://127.0.0.1:" + listener.port + "/session-hooks/" + subscriptionId}
                  label="Copy address"
                />
              ) : null}
              {removing === subscriptionId ? (
                <>
                  <span>Removing this webhook also cancels its waiting events.</span>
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
      {issued ? (
        <div className="meridian-session-webhooks__group">
          <strong>Bearer token for {issued.subscription.source}</strong>
          <span>Copy it now. You’ll only see it once.</span>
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
              disabled={busy || locked}
              onChange={(event) => setNames(event.currentTarget.value)}
            />
          </label>
          <span>Separate names with commas. Match the sender’s capitalization.</span>
          <button type="submit" disabled={!ready} className="meridian-clickable-word">
            Add webhook
          </button>
        </form>
      )}
      {failure ? <AnnouncedLine element="div" politeness="assertive" words={failure} /> : null}
      <details>
        <summary>How to send events</summary>
        <div className="meridian-session-webhooks__group">
          <span>
            Use a local sender or a secure relay on this computer. Send a POST request with a JSON
            body.
          </span>
          <span>
            Set <code>Authorization</code> to <code>Bearer</code> followed by a space and your
            token. Keep it out of the address and body.
          </span>
          <span>
            Set <code>Idempotency-Key</code> to a unique ID for each event. Use the same ID and body
            to retry.
          </span>
          <span>
            Include <code>event</code> and <code>body</code> as text. An optional <code>link</code>{" "}
            can point to a public HTTPS address.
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
