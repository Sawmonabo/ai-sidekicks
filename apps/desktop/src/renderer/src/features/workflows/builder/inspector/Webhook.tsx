import { Popover } from "@base-ui/react/popover";
import { useCallback, useEffect, useId, useState, useSyncExternalStore } from "react";
import type {
  WorkflowWebhookFireOutcome,
  WorkflowWebhookListenerReadResponse,
  WorkflowWebhookTokenRotateRequest,
} from "@ai-sidekicks/contracts/workflow/definition/builder";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { formatDate, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useWorkflowListener } from "#renderer/services/daemon/hooks/useWorkflowListener.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { useRunTimesNow } from "../../hooks/useRunTimesNow.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import type { WorkflowNoticeFeed } from "../../notice-feed.js";

/** The address never includes the bearer token. Only the rotation reply can show it. */
export function Webhook(props: WebhookProps): React.JSX.Element {
  const { feed } = props;
  const clock = useClock();
  const subscribe = useCallback((notify: () => void) => feed.onChange(notify), [feed]);
  const state = useSyncExternalStore(subscribe, () => feed.state);
  if (state.kind === "failed") {
    return (
      <InlineRefusal isQuiet code={state.refusal.code} detail="Couldn't follow webhook changes" />
    );
  }
  if (state.kind === "opening") {
    return <LoadingNotice clock={clock} title="Loading…" />;
  }
  // A gap retires the one-time reply, even on a synchronous reconnect.
  return <ActiveWebhook key={state.attachment} {...props} />;
}

interface WebhookProps {
  readonly saved: WorkflowDefinitionReadResponse;
  readonly feed: WorkflowNoticeFeed;
  readonly locale: string;
  readonly skippedAt: string | undefined;
}

function ActiveWebhook({ saved, feed, skippedAt, locale }: WebhookProps): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const [revision, recheck] = useState(0);
  const { listener, refusal, retry, missing } = useWorkflowListener(revision, {
    feed,
    definitionId: saved.id,
  });
  const activity = listener?.activity;
  const current = activity?.workflowVersionId === saved.workflowVersionId;
  const created = activity?.dates?.createdAt;
  const generation = activity?.dates?.generationId;
  const used = activity?.dates?.lastUsedAt;
  // The trigger already shows both times when this exact call was skipped.
  const latest = current ? activity?.lastFire : undefined;
  const fire = latest?.outcome === "skipped" && latest.at === skippedAt ? undefined : latest;
  const [confirm, setConfirm] = useState<typeof generation>();
  const warning = useId();
  const rotate = useWorkflowCall(async (request: WorkflowWebhookTokenRotateRequest) => {
    const result = await callDaemon(bridge, "workflow.webhookToken.rotate", request);
    // Confirm the generation independently, including after a reply lost in transit.
    recheck((previous) => previous + 1);
    return result;
  });
  const sending = rotate.state.kind === "sending";
  const revealed =
    current &&
    rotate.state.kind === "done" &&
    rotate.state.result.definitionId === saved.id &&
    rotate.state.result.generationId === generation
      ? rotate.state.result.token
      : undefined;
  const datesShown = current && revealed === undefined && created !== undefined;
  const now = useRunTimesNow({
    drawn: datesShown ? [created, used, fire?.at] : [fire?.at],
    isTicking: false,
    isPartOfDayShown: false,
    namesDays: datesShown || fire !== undefined,
  });
  const confirming = generation !== undefined && confirm === generation;
  // Drop the one-time reply from memory after a later save or rotation.
  const expired =
    rotate.state.kind === "done" && (missing || (activity !== undefined && revealed === undefined));
  const reset = rotate.reset;
  useEffect(() => {
    if (expired) reset();
  }, [expired, reset]);
  useAnnounceWhenChanged(
    revealed === undefined
      ? null
      : confirm === undefined
        ? "Token created · Shown once"
        : "Token rotated · Shown once",
    "polite",
  );

  function closeToken(): void {
    setConfirm(undefined);
    reset();
  }

  return (
    <fieldset className="meridian-workflow-fields meridian-workflow-webhook">
      <legend>Address</legend>
      {missing || (listener && !current) ? (
        <AnnouncedLine
          element="span"
          words="The workflow changed · Reopen it to see the current webhook"
          politeness="polite"
        />
      ) : listener ? (
        <Listener listener={listener} id={saved.id} />
      ) : refusal ? (
        <InlineRefusal
          isQuiet
          code={refusal.code}
          detail="Couldn't load webhook status"
          onTryAgain={retry}
        />
      ) : (
        <LoadingNotice clock={clock} title="Loading…" />
      )}
      {!current ? null : revealed !== undefined ? (
        <NewToken token={revealed} done={closeToken} />
      ) : (
        <>
          {datesShown && (
            <small>
              Created{" "}
              <WireFigure
                value={formatDate(created, locale, { nowMilliseconds: now })}
                hoverLabel={formatZonedDateTime(created, locale)}
              />
              {used !== undefined && (
                <>
                  {" · Last used "}
                  <DayClockFigure at={used} nowMs={now} locale={locale} />
                </>
              )}
            </small>
          )}
          {generation === undefined ? (
            <ActionButton
              disabled={sending}
              onClick={() => {
                rotate.take({ definitionId: saved.id, workflowVersionId: saved.workflowVersionId });
              }}
            >
              Create token
            </ActionButton>
          ) : (
            <WorkflowPopover
              label="Rotate token"
              disabled={sending}
              open={confirming}
              onOpenChange={(open) => {
                if (sending) return;
                setConfirm(open ? generation : undefined);
                reset();
              }}
            >
              <div className="meridian-workflow-line">
                <Popover.Close disabled={sending}>Cancel</Popover.Close>
                <ActionButton
                  disabled={sending || !confirming}
                  aria-describedby={warning}
                  onClick={() => {
                    rotate.take({
                      definitionId: saved.id,
                      workflowVersionId: saved.workflowVersionId,
                      expectedGenerationId: generation,
                    });
                  }}
                >
                  Rotate token
                </ActionButton>
              </div>
              <AnnouncedLine
                element="span"
                id={warning}
                words="The old token stops working at once."
                politeness="assertive"
              />
            </WorkflowPopover>
          )}
          {rotate.state.kind === "refused" && (
            <AnnouncedLine
              className="meridian-workflow-webhook__failure"
              element="span"
              politeness="assertive"
              attempt={rotate.state.refusal}
              words={refusedActWords(
                confirm === undefined ? "create token" : "rotate token",
                rotate.state.refusal,
              )}
            />
          )}
        </>
      )}
      {fire !== undefined && (
        <small
          className={
            FIRE_WORDS[fire.outcome].refused ? "meridian-workflow-webhook__failure" : undefined
          }
        >
          Last fire · <DayClockFigure at={fire.at} nowMs={now} locale={locale} />
          {" · "}
          {FIRE_WORDS[fire.outcome].words}
        </small>
      )}
    </fieldset>
  );
}

const FIRE_WORDS: Readonly<
  Record<WorkflowWebhookFireOutcome, { readonly words: string; readonly refused?: boolean }>
> = {
  started: { words: "Run started" },
  skipped: { words: "Skipped" },
  waiting: { words: "Waiting" },
  tokenMismatch: { words: "Refused · Webhook token mismatch", refused: true },
  disabled: { words: "Refused · Workflow disabled", refused: true },
  invalidBody: { words: "Refused · Couldn't read the request body", refused: true },
  refused: { words: "Couldn't start the workflow", refused: true },
};

function Listener({
  listener,
  id,
}: {
  readonly listener: WorkflowWebhookListenerReadResponse;
  readonly id: WorkflowDefinitionReadResponse["id"];
}): React.JSX.Element {
  if (listener.state === "listening") {
    const address = `http://127.0.0.1:${listener.port}/hooks/${id}`;
    return (
      <>
        <Address key={address} address={address} />
        <small>
          One port for every workflow, set in Settings. The address changes only when you change the
          port.
        </small>
      </>
    );
  }
  const reason =
    listener.state === "portTaken"
      ? `Port ${listener.port} is in use`
      : `Couldn't listen on port ${listener.port}`;
  return (
    <AnnouncedLine
      element="span"
      className="meridian-workflow-webhook__failure"
      politeness="assertive"
      words={`${reason} · This workflow has no address until you change the port in Settings`}
    />
  );
}

function Address({ address }: { readonly address: string }): React.JSX.Element {
  const announce = useAnnounce();
  const copy = useClipboardCopy({ text: address }, (outcome) => {
    if (outcome === "copied") announce("Webhook address copied");
    else announce("Couldn't copy the address", "assertive");
  });
  return (
    <div className="meridian-workflow-line">
      <code dir="ltr">{address}</code>
      <CopyButton clipboardCopy={copy} label="Copy the address" look="action" />
    </div>
  );
}

function NewToken({
  token,
  done,
}: {
  readonly token: string;
  readonly done: () => void;
}): React.JSX.Element {
  const announce = useAnnounce();
  const copy = useClipboardCopy({ text: token }, (outcome) => {
    if (outcome === "copied") announce("Token copied");
    else announce("Couldn't copy token", "assertive");
  });
  return (
    <>
      <small>Bearer token · Shown once</small>
      <code dir="ltr">{token}</code>
      <div className="meridian-workflow-line">
        <CopyButton clipboardCopy={copy} label="Copy token" look="action" />
        <ActionButton onClick={done}>Done</ActionButton>
      </div>
    </>
  );
}
