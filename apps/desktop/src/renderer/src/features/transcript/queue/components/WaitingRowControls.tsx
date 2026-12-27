// What a waiting row carries beyond its words, for a message or a held compaction alike: `Queued`
// while the service is out of reach, or not delivered at all with its try-again words and its
// reason, and the acts on it. While it waits it offers a grip beside the message that moves it,
// and under it `Edit` on a message, `Remove` and, while a turn runs, `Send now`; once its delivery
// failed it keeps its look and reads `Not delivered · Retry · Edit` on one line, only
// `Not delivered` in red, without `Edit` on a compaction, which carries no words, and its reason
// under it. An uncertain delivery warns before Retry, including on focus. A refused act reads
// `Couldn't <act>` under the row. A send the service has not
// answered yet has no item to act on, so it carries none of them.

import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import { useContext } from "react";
import { Menu } from "@base-ui/react/menu";
import { CoarsePointerContext } from "#renderer/components/OwnerWindow/context.js";
import { MoveMenuPopup } from "#renderer/components/OverlayPopups/MoveMenuPopup.js";
import type { QueueItemState } from "@ai-sidekicks/contracts/run/queue";

import { handBackOf, isHandOffSeed } from "../item-words.js";
import { MessageFiles } from "./MessageFiles.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { refusedActCause } from "#renderer/lib/code-words.js";
import { commandFailedLine } from "#renderer/registries/commands/refusal.js";
import type { GlyphName } from "#renderer/styles/glyphs.js";
import type { WaitingRow } from "../placement.js";
import {
  deliveryFailure,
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
 * A waiting row reads `Queued` offline. A known failure keeps its reason until resolved, even
 * when the connection is lost.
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
  const { drag, moveRow, lastMove, movableKeys } = waitingRows;
  const coarse = useContext(CoarsePointerContext);
  // The moved row names its new place; the move's own record is its attempt, so a second move to
  // the same place is said again.
  const movedHere = lastMove?.rowKey === rowKey ? lastMove : undefined;
  useAnnounceWhenChanged(movedHere?.sentence, "polite", { attempt: movedHere });
  if (
    waitingRow.item?.state !== WAITING_STATE ||
    waitingRows.isServiceUnreachable ||
    isHandOffSeed(waitingRow.item) ||
    waitingRows.editingRowKey === rowKey
  ) {
    return null;
  }
  const disabled = waitingRows.queue.pendingItemIds.has(waitingRow.item.id);
  const onKeyDown = (event: React.KeyboardEvent): void => {
    if (event.key === "ArrowUp" || event.key === "ArrowDown") {
      event.preventDefault();
      moveRow(rowKey, event.key === "ArrowUp" ? -1 : 1);
    }
  };
  const grip = {
    disabled,
    className: "meridian-waiting-row__grip",
    "aria-label": "Move",
    ref: drag.handleRef(rowKey),
  };
  if (!coarse) return <button type="button" {...grip} onKeyDown={onKeyDown} />;
  const index = movableKeys.indexOf(rowKey);
  return (
    <Menu.Root>
      <Menu.Trigger
        {...grip}
        onKeyDown={(event) => {
          onKeyDown(event);
          if (event.defaultPrevented) event.preventBaseUIHandler();
        }}
      />
      <MoveMenuPopup
        choices={[
          {
            label: "Move up",
            move: !disabled && index > 0 ? () => moveRow(rowKey, -1) : undefined,
          },
          {
            label: "Move down",
            move:
              !disabled && index >= 0 && index + 1 < movableKeys.length
                ? () => moveRow(rowKey, 1)
                : undefined,
          },
        ]}
      />
    </Menu.Root>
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
    waitingRows.isServiceUnreachable ||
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
                  callFormByPick:
                    waitingRows.sessionStore.sentMessages.pressFor(item)?.callFormByPick,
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
  const locked = useConversationLock() !== undefined;
  const { rowKey } = props;
  const { item } = props.waitingRow;
  const { queue, composerRequests, refusal, runAct } = props.waitingRows;
  const failed = props.waitingRow.sent?.failedCopy;
  const offline = props.waitingRows.isServiceUnreachable;
  if (offline && failed === undefined && item?.state !== RETRYABLE_STATE) {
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
  const { heading, reason, mayDuplicate } = deliveryFailure(queued?.notDeliveredReason);
  const reasons = failed?.reasons ?? (mayDuplicate || reason === undefined ? [] : [reason]);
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
          const sent = props.waitingRows.sessionStore.sentMessages;
          const handBack = handBackOf(queued, sent.pressFor(queued));
          runAct(rowKey, "Edit", "queue-cancel", () =>
            queue.cancelItem(queued.id, async () => {
              sent.takePress(queued);
              await composerRequests.returnToDraft(handBack);
            }),
          );
        });
  return (
    <>
      <p className="meridian-waiting-row__notice">
        <span className="meridian-waiting-row__not-delivered">{heading}</span> ·{" "}
        {mayDuplicate && <span className="meridian-waiting-row__warning">{reason} · </span>}
        <TryAgainButton
          word="Retry"
          {...(mayDuplicate && { description: reason })}
          disabled={locked || isPending || offline}
          onPress={retry}
        />
        {edit === undefined ? null : (
          <>
            {" · "}
            <button
              type="button"
              className="meridian-clickable-word"
              disabled={locked || isPending || (offline && failed === undefined)}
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
  const locked = useConversationLock() !== undefined;
  return (
    <button
      type="button"
      className="meridian-icon-action meridian-waiting-row__action"
      disabled={props.isPending || (locked && (props.word === "Send now" || props.word === "Edit"))}
      aria-busy={props.isPending}
      onClick={props.onPress}
    >
      <Glyph name={props.icon} />
      {props.word}
    </button>
  );
}

// Show only the provider's own words or a known cause after the action.
function refusedActLine(refused: WaitingRowRefusal): string {
  return commandFailedLine({ title: refused.act }, refusedActCause(refused.refusal));
}
