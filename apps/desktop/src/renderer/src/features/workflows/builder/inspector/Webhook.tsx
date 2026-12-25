import { useId, useState } from "react";
import type { WorkflowWebhookListenerReadResponse } from "@ai-sidekicks/contracts/workflow/definition/builder";
import type {
  WorkflowDefinitionReadResponse,
  WorkflowWebhookFireOutcome,
} from "@ai-sidekicks/contracts/workflow/definition/methods";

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
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { ActionButton } from "../../components/ActionButton.js";
import { useRunTimesNow } from "../../hooks/useRunTimesNow.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";

/** The address never includes the bearer token. Only the rotation reply can show it. */
export function Webhook({
  saved,
  setting,
}: {
  readonly saved: WorkflowDefinitionReadResponse;
  readonly setting: WorkflowEditing["setting"];
}): React.JSX.Element {
  const bridge = usePlatformBridge();
  const clock = useClock();
  const locale = useClockLocale();
  const { listener, refusal, retry } = useWorkflowListener();
  const created = saved.webhookTokenCreatedAt;
  const used = saved.webhookTokenLastUsedAt;
  const fire = saved.webhookLastFire;
  const now = useRunTimesNow({
    drawn: [created, used, fire?.at],
    isTicking: false,
    isPartOfDayShown: false,
    namesDays: created !== undefined || fire !== undefined,
  });
  const [confirm, setConfirm] = useState<typeof created>();
  const warning = useId();
  const rotate = useWorkflowCall(async (definitionId: typeof saved.id) => {
    const result = await callDaemon(bridge, "workflow.webhookToken.rotate", { definitionId });
    // Keep the date on the definition even if this inspector closed during the write.
    if (result.status === "served" && result.value.definitionId === definitionId) {
      setting({ webhookTokenCreatedAt: result.value.createdAt });
    }
    return result;
  });
  const sending = rotate.state.kind === "sending";
  const revealed =
    rotate.state.kind === "done" &&
    rotate.state.result.definitionId === saved.id &&
    rotate.state.result.createdAt === created
      ? rotate.state.result.token
      : undefined;
  const confirming = created !== undefined && confirm === created;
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
    rotate.reset();
  }

  return (
    <fieldset className="meridian-workflow-fields meridian-workflow-webhook">
      <legend>Address</legend>
      {listener ? (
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
      {revealed !== undefined ? (
        <NewToken token={revealed} done={closeToken} />
      ) : (
        <>
          {created !== undefined && (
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
          {confirming && (
            <AnnouncedLine
              element="span"
              id={warning}
              words="The old token stops working at once."
              politeness="assertive"
            />
          )}
          <div className="meridian-workflow-line">
            {confirming && (
              <ActionButton disabled={sending} onClick={closeToken}>
                Cancel
              </ActionButton>
            )}
            <ActionButton
              disabled={sending}
              aria-describedby={confirming ? warning : undefined}
              onClick={() => {
                if (created !== undefined && !confirming) setConfirm(created);
                else rotate.take(saved.id);
              }}
            >
              {created === undefined ? "Create token" : "Rotate token"}
            </ActionButton>
          </div>
          {rotate.state.kind === "refused" && (
            <AnnouncedLine
              className="meridian-workflow-webhook__failure"
              element="span"
              politeness="assertive"
              attempt={rotate.state.refusal}
              words={refusedActWords(
                created === undefined ? "create token" : "rotate token",
                rotate.state.refusal,
              )}
            />
          )}
        </>
      )}
      {fire !== undefined && (
        <small
          className={
            fire.outcome === "tokenMismatch" ? "meridian-workflow-webhook__failure" : undefined
          }
        >
          Last fire · <DayClockFigure at={fire.at} nowMs={now} locale={locale} />
          {" · "}
          {FIRE_WORDS[fire.outcome]}
        </small>
      )}
    </fieldset>
  );
}

const FIRE_WORDS: Readonly<Record<WorkflowWebhookFireOutcome, string>> = {
  started: "Run started",
  skipped: "Skipped",
  waiting: "Waiting",
  tokenMismatch: "Refused · Webhook token mismatch",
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
