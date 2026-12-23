// What a waiting row carries beyond its words, for a message or a held compaction alike: `Queued`
// while the service is out of reach, or not delivered at all with its try-again words and its
// reason, and the acts on it. While it waits it offers a grip beside the message that moves it,
// and under it `Edit` on a message, `Remove` and, while a turn runs, `Send now`; once its delivery
// failed it keeps its look and reads `Not delivered · Retry · Edit` on one line, only
// `Not delivered` in red, without `Edit` on a compaction, which carries no words, and its reason
// under it. A refused act reads `Couldn't <act>` under the row. A send the service has not
// answered yet has no item to act on, so it carries none of them.

import type { QueueItemState } from "@ai-sidekicks/contracts/run/queue";

import { handBackOf, isHandOffSeed } from "../item-words.js";
import { MessageFiles } from "./MessageFiles.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { refusalWords } from "#renderer/lib/code-words.js";
import { NOT_DELIVERED_WORDS } from "#renderer/lib/not-delivered-words.js";
import { commandFailedLine } from "#renderer/registries/commands/refusal.js";
import { GLYPH_SIZE_ROW, type GlyphName } from "#renderer/styles/glyphs.js";
import type { WaitingRow } from "../placement.js";
import {
  notDeliveredReasonLine,
  type WaitingRowAct,
  type WaitingRowRefusal,
  type WaitingRows,
} from "../waiting-rows.js";

import "./WaitingRowControls.css";

/** The one state a queue item can still be moved, edited, taken back or sent now from. */
const WAITING_STATE = "queued" satisfies QueueItemState;

/** The one state an item can be sent again from; its literal type narrows the item to it. */
const RETRYABLE_STATE = "notDelivered" satisfies QueueItemState;

/** What a waiting row's lines, grip and acts read: the row, its key, and the feed's acts. */
export interface WaitingRowControlsProps {
  readonly rowKey: string;
  readonly waitingRow: WaitingRow;
  readonly waitingRows: WaitingRows;
}

/**
 * The lines under a waiting row's words: `Queued` alone while the service is out of reach, since
 * nothing can be sent until it answers; else `Not delivered · Retry · Edit` once its delivery
 * failed, with its reason on one line under it where it has one, and a refused act's line.
 */
export function WaitingRowNotice(props: WaitingRowControlsProps): React.JSX.Element | null {
  const { item, sent } = props.waitingRow;
  return (
    <>
      {props.waitingRows.editingRowKey === props.rowKey ? null : (
        <MessageFiles
          sessionId={props.waitingRows.sessionStore.sessionId}
          files={sent?.files}
          attachments={item?.kind === "message" ? item.attachments : undefined}
        />
      )}
      <DeliveryNotice {...props} />
    </>
  );
}

/**
 * The grip that moves an item still waiting, drawn beside its message: dragged, or moved one place
 * by ↑ and ↓. A row the draft is editing has none, since its words are in the draft.
 */
export function WaitingRowGrip(props: WaitingRowControlsProps): React.JSX.Element | null {
  const { rowKey, waitingRow, waitingRows } = props;
  const { drag, moveRow, lastMove } = waitingRows;
  // The moved row names its new place; the move's own record is its attempt, so a second move to
  // the same place is said again.
  const movedHere = lastMove?.rowKey === rowKey ? lastMove : undefined;
  useAnnounceWhenChanged(movedHere?.sentence, "polite", { attempt: movedHere });
  if (
    waitingRow.item?.state !== WAITING_STATE ||
    isHandOffSeed(waitingRow.item) ||
    waitingRows.editingRowKey === rowKey
  ) {
    return null;
  }
  return (
    <button
      type="button"
      ref={drag.handleRef(rowKey)}
      disabled={waitingRows.queue.pendingItemIds.has(waitingRow.item.id)}
      className="meridian-waiting-row__grip"
      aria-label="Move"
      onKeyDown={(event) => {
        if (event.key === "ArrowUp" || event.key === "ArrowDown") {
          event.preventDefault();
          moveRow(rowKey, event.key === "ArrowUp" ? -1 : 1);
        }
      }}
    />
  );
}

/**
 * The acts under an item still waiting: `Edit` on a message, `Remove` and, while a turn runs,
 * `Send now`. A row the draft is editing offers none, since its words are in the draft.
 */
export function WaitingRowControls(props: WaitingRowControlsProps): React.JSX.Element | null {
  const { rowKey, waitingRow, waitingRows } = props;
  const { item } = waitingRow;
  const { queue, composerRequests, runAct } = waitingRows;
  if (
    item?.state !== WAITING_STATE ||
    isHandOffSeed(item) ||
    waitingRows.editingRowKey === rowKey
  ) {
    return null;
  }
  const queueItemId = item.id;
  const isPending = queue.pendingItemIds.has(queueItemId);
  return (
    <span className="meridian-waiting-row__acts">
      {item.kind === "message" ? (
        <WaitingRowAction
          word="Edit"
          icon="pencil"
          isPending={isPending}
          onPress={() => {
            runAct(rowKey, "Edit", "queue-edit", () =>
              queue.actOnItem(queueItemId, async () => {
                const started = composerRequests.beginEdit({
                  rowKey,
                  queueItemId,
                  original: item,
                  content: item.content,
                  attachments: item.attachments ?? [],
                });
                if (!started) {
                  throw new Error("This conversation has no open composer.");
                }
              }),
            );
          }}
        />
      ) : null}
      <WaitingRowAction
        word="Remove"
        icon="trash"
        isPending={isPending}
        onPress={() => {
          runAct(rowKey, "Remove", "queue-cancel", () => queue.cancelItem(queueItemId));
        }}
      />
      {waitingRows.hasActiveTurn ? (
        <WaitingRowAction
          word="Send now"
          icon="bolt"
          isPending={isPending}
          onPress={() => {
            runAct(rowKey, "Send now", "queue-send-now", () =>
              queue.actOnItem(queueItemId, () => composerRequests.sendNow(queueItemId)),
            );
          }}
        />
      ) : null}
    </span>
  );
}

function DeliveryNotice(props: WaitingRowControlsProps): React.JSX.Element | null {
  const { rowKey } = props;
  const { item } = props.waitingRow;
  const { queue, composerRequests, refusal, runAct } = props.waitingRows;
  const failed = props.waitingRow.sent?.failedCopy;
  if (failed === undefined && props.waitingRows.isServiceUnreachable) {
    return <p className="meridian-waiting-row__notice">Queued</p>;
  }
  const refusalLine =
    refusal?.rowKey === rowKey ? (
      // A refused act sent nothing: the row stays as it was and says so under itself, quietly.
      <span className="meridian-waiting-row__refusal">
        <InlineRefusal
          code={refusal.refusal.code}
          detail={refusedActLine(refusal)}
          attempt={refusal}
          isQuiet
        />
      </span>
    ) : null;
  if (failed === undefined && item?.state !== RETRYABLE_STATE) {
    return refusalLine;
  }
  const queued = item?.state === RETRYABLE_STATE ? item : undefined;
  const isPending = queued !== undefined && queue.pendingItemIds.has(queued.id);
  const reason =
    queued === undefined ? undefined : notDeliveredReasonLine(queued.notDeliveredReason);
  const reasons = failed?.reasons ?? (reason === undefined ? [] : [reason]);
  const retry =
    failed?.retry ??
    (() => {
      if (queued !== undefined) {
        runAct(rowKey, "Retry", "queue-retry", () => queue.retryItem(queued.id));
      }
    });
  const edit =
    failed?.edit ??
    (queued?.kind !== "message"
      ? undefined
      : () => {
          runAct(rowKey, "Edit", "queue-cancel", () =>
            queue.cancelItem(queued.id, async () => {
              const saveRefusal = await composerRequests.returnToDraft(handBackOf(queued));
              if (saveRefusal !== undefined) {
                composerRequests.postLateRefusal(saveRefusal);
              }
            }),
          );
        });
  return (
    <>
      <p className="meridian-waiting-row__notice">
        <span className="meridian-waiting-row__not-delivered">{NOT_DELIVERED_WORDS}</span> ·{" "}
        <TryAgainButton word="Retry" disabled={isPending} onPress={retry} />
        {edit === undefined ? null : (
          <>
            {" · "}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={isPending}
              onClick={edit}
            >
              Edit
            </button>
          </>
        )}
      </p>
      {reasons.map((line, index) => (
        <HoverLabel key={index} text={line} textRole="visible-text">
          <p className="meridian-waiting-row__notice meridian-waiting-row__reason" tabIndex={0}>
            {line}
          </p>
        </HoverLabel>
      ))}
      {refusalLine}
    </>
  );
}

function WaitingRowAction(props: {
  readonly word: WaitingRowAct;
  readonly icon: GlyphName;
  readonly isPending: boolean;
  readonly onPress: () => void;
}): React.JSX.Element {
  return (
    <button
      type="button"
      className="meridian-icon-action meridian-waiting-row__action"
      disabled={props.isPending}
      aria-busy={props.isPending}
      onClick={props.onPress}
    >
      <Glyph name={props.icon} size={GLYPH_SIZE_ROW} />
      {props.word}
    </button>
  );
}

// `Couldn't <act>`, then the refusal code's words where the code has any; never the service's own
// sentence, which can name an id.
function refusedActLine(refused: WaitingRowRefusal): string {
  return commandFailedLine(
    { title: refused.act },
    refusalWords(refused.refusal.code, refused.refusal.reason),
  );
}
