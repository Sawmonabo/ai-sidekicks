// The transcript's row renderer: one row through the card its kind names. It holds no state: a
// call's fold press and its output's `Show all` go to the feed's folds, because the virtualizer
// unmounts rows scrolled out of range, and every press that changes the row's height asks the feed
// to hold the row where it stands. A row read from history carries its body, which the
// cards draw. The same bodies grow in place on the stream. A type the kind table does not name has no
// card, and `drawsTranscriptRowBody` says so before the feed lists it.

import { useCallback, useContext, useMemo, useState, useSyncExternalStore } from "react";

import { useRowReveal } from "../reveal/hooks/useRowReveal.js";
import { useRowToggle } from "./hooks/useRowToggle.js";
import { MachineBody } from "./bodies/MachineBody.js";
import { type OutputOpening } from "./bodies/OutputHeightCut.js";
import { type TranscriptRowProps } from "./renderer.js";
import { DeliveredMessage } from "./DeliveredMessage.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { FootnoteRegistry } from "./markdown/footnotes/registry.js";
import { MessageRow, type MessageRowProps } from "./MessageRow.js";
import { classifyTranscriptRow } from "./kind.js";
import { ThinkingRow } from "./thinking/ThinkingRow.js";
import { ThinkingRowWithRead } from "./thinking/ThinkingRowWithRead.js";
import { reasoningRunIdOf } from "./thinking/reasoning-reading.js";
import type { PlanProposedPayload } from "@ai-sidekicks/contracts/plan";
import type { PlanMessage } from "@ai-sidekicks/contracts/run/queue";
import { PlanRow, SeedPlan } from "./PlanRow.js";
import type { QuestionAskedPayload } from "@ai-sidekicks/contracts/question";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { WorkflowRow } from "./WorkflowRow.js";
import { ToolRow } from "./ToolRow.js";
import {
  WaitingRowControls,
  WaitingRowGrip,
  WaitingRowNotice,
} from "../queue/components/WaitingRowControls.js";
import { WaitingRowsContext } from "../queue/waiting-rows.js";
import type { ProjectedTranscriptRow } from "#renderer/store/session/entities/vocabulary.js";

/**
 * One row, through the card its kind names. The classifier decides once and this switch spends
 * the answer, so the glyph and label match what the cards read anywhere else. Throws for a row
 * with no card, which `drawsTranscriptRowBody` keeps out of the list.
 */
export function TranscriptRow(props: TranscriptRowProps): React.JSX.Element {
  const [footnotes] = useState(() => new FootnoteRegistry());
  const { toggleCallFold, openOutput, toggleOutput, holdRowInPlace } = useRowToggle();
  const rowId = props.row.id;
  // The fold goes to the feed, not to local state, which would die when the virtualizer unmounts
  // the row.
  const toggleFold = useCallback(() => {
    toggleCallFold(rowId);
  }, [rowId, toggleCallFold]);
  const isOutputOpened = props.isOutputOpened;
  const outputOpening = useMemo<OutputOpening>(
    () => ({
      isOpened: isOutputOpened,
      open: () => {
        openOutput(rowId);
      },
    }),
    [isOutputOpened, openOutput, rowId],
  );
  const holdRow = useCallback(() => {
    holdRowInPlace(rowId);
  }, [rowId, holdRowInPlace]);

  const rowKind = classifyTranscriptRow(props.row);
  // The reasoning read is armed in the component that renders it, not here: an ordinary row would
  // build a reading for a control it does not draw, and on a mounted window that per-row
  // machinery was the frame a streaming lane spent and the heap a long-open window kept. Only the
  // pure read the branch turns on stays here.
  const attributedRunId = reasoningRunIdOf(props.row);
  // The live-text lane is the row, matching `MessageContent`'s `liveText`: keying on the run
  // would give two machine rows of one turn one body. It arrives through the per-row reveal
  // channel, not the renderer's props, as the lane's handle rather than its text, and is
  // `undefined` for every row of a settled log.
  const liveText = useRowReveal(rowId);
  // A person's message the agent has not taken yet, from the press on. A row that does not wait
  // reads `undefined` however the waiting rows change, so it does not render for them.
  const waitingRowsChannel = useContext(WaitingRowsContext);
  const waitingRows = useSyncExternalStore(
    waitingRowsChannel?.subscribe ?? subscribeToNothing,
    () => waitingRowsChannel?.waitingRowsOf(rowId),
  );
  const waitingRow = waitingRows?.waitingRowByKey.get(rowId);

  if (rowKind === undefined) {
    // The feed leaves such a row out of its list, so reaching here is a broken composition, not a
    // row to draw as a blank band.
    throw new Error(`TranscriptRow has no card for a ${props.row.type} row.`);
  }
  switch (rowKind.kind) {
    case "plan": {
      const source = projectedPayload(props.row) as unknown as PlanProposedPayload;
      const session = waitingRowsChannel?.sessionStore;
      if (!session) throw new Error("A plan needs its session.");
      return (
        <PlanRow
          session={session}
          timestamp={props.row.timestamp}
          source={source}
          text={source.text}
        />
      );
    }
    case "question": {
      const Options = findComposerRenderers()?.questionOptions;
      if (Options === undefined) throw new Error("No composer is registered for this question");
      return (
        <Options
          asked={projectedPayload(props.row) as unknown as QuestionAskedPayload}
          pickedLabels={props.row.pickedLabels}
        />
      );
    }
    case "workflow":
      return <WorkflowRow activity={props.row.workflow!} />;
    case "tool-call":
      return (
        <ToolRow
          row={props.row}
          isChanging={props.isChanging}
          density={props.density}
          footnotes={footnotes}
          {...(props.row.content === undefined ? {} : { content: props.row.content })}
          {...(liveText === undefined ? {} : { liveText })}
          holdRowInPlace={holdRow}
          onDensityToggle={toggleFold}
          outputOpening={outputOpening}
        />
      );
    case "user-message":
    case "agent-message":
    case "thinking": {
      const sessionStore = waitingRowsChannel?.sessionStore;
      const plan =
        waitingRow?.item?.kind === "planMessage"
          ? waitingRow.item.planMessage
          : (projectedPayload(props.row)["planMessage"] as PlanMessage | undefined);
      const delivered =
        rowKind.kind === "user-message" &&
        waitingRow === undefined &&
        !props.isSuperseded &&
        plan === undefined &&
        sessionStore !== undefined;
      const card: MessageRowProps = {
        row: props.row,
        rowKind,
        density: props.density,
        footnotes,
        ...(props.row.content === undefined ? {} : { content: props.row.content }),
        ...(liveText === undefined ? {} : { liveText }),
        holdRowInPlace: holdRow,
        replyRowIds: props.replyRowIds,
        outputOpening,
        editControl: undefined,
        waiting:
          waitingRow === undefined || waitingRows === undefined
            ? undefined
            : {
                notice: (
                  <WaitingRowNotice
                    rowKey={rowId}
                    waitingRow={waitingRow}
                    waitingRows={waitingRows}
                  />
                ),
                controls: (
                  <WaitingRowControls
                    rowKey={rowId}
                    waitingRow={waitingRow}
                    waitingRows={waitingRows}
                  />
                ),
                grip: (
                  <WaitingRowGrip
                    rowKey={rowId}
                    waitingRow={waitingRow}
                    waitingRows={waitingRows}
                  />
                ),
                isEditing: waitingRows.editingRowKey === rowId,
                cardRef: waitingRows.drag.itemRef(rowId),
              },
        thinkingRow:
          rowKind.kind !== "thinking" ? undefined : (
            <ThinkingRow isOpened={isOutputOpened} onToggle={() => toggleOutput(rowId)}>
              {props.row.content === undefined && liveText === undefined ? (
                <ThinkingRowWithRead
                  runId={attributedRunId}
                  rowId={rowId}
                  holdRowInPlace={holdRow}
                />
              ) : (
                <MachineBody
                  content={props.row.content}
                  liveText={liveText}
                  sourceId={rowId}
                  readOutputKind={() => "prose"}
                  label={rowKind.label}
                  footnotes={footnotes}
                  holdRowInPlace={holdRow}
                  opening={outputOpening}
                  isReasoning
                />
              )}
            </ThinkingRow>
          ),
      };
      if (plan?.seedArtifactId && sessionStore) {
        return (
          <>
            <MessageRow {...card} />
            <SeedPlan
              artifactId={plan.seedArtifactId}
              session={sessionStore}
              timestamp={props.row.timestamp}
            />
          </>
        );
      }
      return delivered ? (
        <DeliveredMessage {...card} session={sessionStore} />
      ) : (
        <MessageRow {...card} />
      );
    }
  }
}

/**
 * Whether `TranscriptRow` draws a card for this row: only a row the kind table names has one. The
 * same classification the row's own switch spends, so the two cannot disagree.
 */
export function drawsTranscriptRowBody(row: ProjectedTranscriptRow): boolean {
  const kind = classifyTranscriptRow(row)?.kind;
  if (kind === "thinking") {
    const { content } = row;
    return (
      content?.status !== "unavailable" &&
      (content?.status !== "available" || content.body.length > 0)
    );
  }
  return kind !== undefined;
}

/** Outside a feed no row waits, so there is nothing to watch. */
function subscribeToNothing(): () => void {
  return () => undefined;
}
