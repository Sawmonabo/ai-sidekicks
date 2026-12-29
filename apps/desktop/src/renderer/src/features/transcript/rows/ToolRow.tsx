import { useContext, useLayoutEffect, useMemo, useSyncExternalStore } from "react";
import { COMMAND_OUTPUT_TAIL_BYTES } from "@ai-sidekicks/contracts/command";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { RunningCommandRow } from "#renderer/components/RunningCommandRow/RunningCommandRow.js";
import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import type { LiveCommand } from "#renderer/lib/running-command.js";
import { toolDisplayName } from "#renderer/lib/tool-labels.js";
import { publishedTextOf } from "#renderer/lib/text/published.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import {
  inlineCardRegistry,
  type InlineCardPropsByKind,
} from "#renderer/registries/inline-cards/registry.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import {
  opensCommand,
  RunningCommandsContext,
  type RunningCommandsReading,
} from "#renderer/store/session/commands.js";
import { withoutResidualEscapesInPieces } from "./ansi/escape-sequences.js";
import { AnsiOutput } from "./ansi/AnsiOutput.js";
import { AnsiOutputPreparation } from "./ansi/preparation.js";
import { PreparedBodiesContext } from "./prepared-bodies.js";
import { ToolOutput } from "./bodies/ToolOutput.js";
import type { ToolRowProps } from "./card-props.js";
import { RowToggleContext } from "./RowToggleProvider.js";
import { type FullBodyReads, FullBodyReadsContext } from "./full-body-reads.js";
import { useClippedSubject } from "./hooks/useClippedSubject.js";
import { hasToolBody } from "./kind.js";
import { SessionToolRow } from "./SessionToolRow.js";
import {
  allowsToolOutput,
  isShortToolOutput,
  toolResultLine,
  toolRowHeadingOf,
} from "./tool-heading.js";
import { compactSubject, toolArguments } from "./tool-arguments.js";
import { ToolFile } from "./ToolFile.js";
import { ToolInput } from "./ToolInput.js";
import { ToolLine } from "./ToolLine.js";
import { ReviewerDecision } from "./ReviewerDecision.js";
import "./ToolRow.css";

/** One tool's input and result, including live commands and calls to another session. */
export function ToolRow(props: ToolRowProps): React.JSX.Element {
  const running = useContext(RunningCommandsContext)?.rows.find(
    ({ command }) => props.row.commandEnd === undefined && opensCommand(props.row, command),
  );
  if (props.row.sessionTool !== undefined) return <SessionToolRow {...props} />;
  if (running !== undefined)
    return <RunningTool key={running.command.outputId} command={running} row={props} />;
  return <ProviderToolRow {...props} />;
}

function ProviderToolRow(props: ToolRowProps): React.JSX.Element {
  const { row, liveText } = props;
  const heading = toolRowHeadingOf(row, props.isChanging);
  const statuses = useContext(RunningCommandsContext)?.statuses;
  const { word, file, argument, failed, exit, outcome } = heading;
  const workspace = useContext(WorkspaceFiles);
  const toggles = useContext(RowToggleContext);
  const patchCall = workspace?.isProject ? heading.patchCall : undefined;
  const originalName = heading.originalName === word ? undefined : heading.originalName;
  const invocation = useInvocation(props, heading);
  const hasOutput =
    allowsToolOutput(row) &&
    (liveText !== undefined || (heading.outputId !== undefined && hasToolBody(row)));
  const output = hasOutput
    ? (liveText ?? (row.content?.status === "available" ? row.content.body : undefined))
    : undefined;
  const fullReads = useContext(FullBodyReadsContext);
  const ownerWindow = useOwnerWindow();
  const canCopy =
    output !== undefined ||
    (hasOutput && row.content?.status === "large" && fullReads !== undefined);
  const copy = useClipboardCopy(() => {
    if (output) {
      const text = withoutResidualEscapesInPieces(output, ownerWindow);
      return text instanceof Promise ? text.then((stripped) => ({ text: stripped })) : { text };
    }
    if (!fullReads || heading.outputId === undefined) throw new Error("Output unavailable");
    return fullReads.readFullBody(heading.outputId).then(async (reply) => {
      if (reply.status === "refused") throw new RefusalError(reply.refusal);
      if (reply.value.status === "unavailable") throw new Error("Output unavailable");
      return {
        text: await withoutResidualEscapesInPieces(publishedTextOf(reply.value.body), ownerWindow),
      };
    });
  });

  const short = output !== undefined && !liveText && isShortToolOutput(output);
  // A short or absent result can still have a full invocation to inspect. The feed
  // owns the one disclosure, including when the result arrives after it was opened.
  const hasDetails = hasOutput || !!patchCall || !!invocation.input;
  const open = !hasDetails || props.density === "expanded";
  const summary =
    failed || !open || outcome !== undefined || !hasOutput ? toolResultLine(heading, output) : "";
  const copyOutput =
    open && canCopy ? (
      <span
        className={copy.status === "rest" ? "meridian-transcript-row-layout__revealed" : undefined}
      >
        <CopyButton look="action" label="Copy output" clipboardCopy={copy} />
      </span>
    ) : null;
  const body =
    open && hasOutput && !(failed && short && !outcome) ? (
      <div className="meridian-tool-card__payload">
        <ToolOutput
          content={row.content}
          liveText={liveText}
          sourceId={row.id}
          largeBodyId={heading.outputId}
          footnotes={props.footnotes}
          label={`Output of ${toolDisplayName(heading)}`}
          opening={props.outputOpening}
          holdRowInPlace={props.holdRowInPlace}
        />
        {copyOutput}
      </div>
    ) : null;
  const hasReason = !!summary || exit !== undefined;
  const reason =
    row.toolDecision?.kind === "blocked" ? (
      <div>
        {exit && <span className="meridian-transcript-tool__exit">{exit}</span>}
        <ReviewerLines row={row} />
      </div>
    ) : hasReason ? (
      <div className="meridian-transcript-tool__reason">
        {exit === undefined ? null : <span className="meridian-transcript-tool__exit">{exit}</span>}
        {exit && summary ? " " : null}
        {summary ? (
          <HoverLabel text={summary} textRole="visible-text">
            <span
              className="meridian-transcript-tool__summary"
              data-complete={(open && (short || !hasOutput)) || undefined}
            >
              {summary}
            </span>
          </HoverLabel>
        ) : null}
      </div>
    ) : null;
  const renderChanges: InlineCardPropsByKind["patches"]["renderChanges"] = (changes, counts) => (
    <ToolLine
      word={word}
      family={heading.family}
      server={heading.server}
      originalName={originalName}
      subject={
        file ? (
          <ToolFile file={file} label={invocation.subject} cell={heading.cell} />
        ) : (
          invocation.subject
        )
      }
      subjectTitle={file ? argument : invocation.subject}
      abbreviated={!!file && argument !== invocation.subject}
      humanSubject={!file && argument !== invocation.subject}
      changes={
        counts ? (
          <span className="meridian-transcript-tool__counts">
            <span>+{formatCount(counts.insertions)}</span>{" "}
            <span>−{formatCount(counts.deletions)}</span>
          </span>
        ) : null
      }
      elapsed={heading.elapsed}
      startedAt={heading.startedAt}
      failed={failed}
      open={open}
      onToggle={hasDetails ? props.onDensityToggle : undefined}
      subjectRef={invocation.subjectRef}
      input={
        patchCall && invocation.input && props.outputOpening && toggles ? (
          <>
            <button
              type="button"
              className="meridian-disclosure-trigger"
              aria-expanded={props.outputOpening.isOpened}
              onClick={() => toggles.toggleOutput(row.id)}
            >
              {props.outputOpening.isOpened ? "Hide input" : "Show input"}
            </button>
            {props.outputOpening.isOpened && invocation.input}
          </>
        ) : (
          invocation.input
        )
      }
      patches={changes}
      result={
        statuses && heading.startedAt !== undefined ? (
          <ToolProgress row={row} statuses={statuses}>
            {reason ?? body}
          </ToolProgress>
        ) : (
          (reason ?? body)
        )
      }
    >
      {body === null ? copyOutput : hasReason ? body : null}
    </ToolLine>
  );
  if (!patchCall) return renderChanges(null);
  const patches = inlineCardRegistry.render(
    {
      kind: "patches",
      ...patchCall,
      held: toggles?.cardFolds,
      open,
      renderChanges,
    },
    row.id,
  );
  return <>{patches ?? renderChanges(null)}</>;
}

// Reuse the normal waiting line until progress arrives and after it clears.
function ToolProgress({
  row,
  statuses,
  children,
}: Pick<ToolRowProps, "row"> & {
  readonly statuses: RunningCommandsReading["statuses"];
  readonly children: React.ReactNode;
}): React.ReactNode {
  const line = useSyncExternalStore(statuses.subscribe, () => statuses.read(row));
  useAnnounceWhenChanged(line?.status ?? null, "polite", {
    isReadSettlement: true,
    isStanding: line?.isReplay,
  });
  if (!line?.status) return children;
  return (
    <div className="meridian-transcript-tool__reason">
      <span className="meridian-transcript-tool__summary" data-complete>
        {line.status}
      </span>
    </div>
  );
}

// An invocation identical to its heading still needs the whole line if the heading clips it.
function useInvocation(props: ToolRowProps, heading: ReturnType<typeof toolRowHeadingOf>) {
  const { row } = props;
  const { argument } = heading;
  const input = useMemo(() => toolArguments(row, argument), [row, argument]);
  const subject = props.density === "collapsed" ? compactSubject(heading, input) : argument;
  const { subjectLine, clipped } = useClippedSubject(
    subject,
    props.density === "expanded" &&
      input?.kind === "text" &&
      (input.text === argument || input.details !== undefined),
  );
  return {
    subjectRef: subjectLine,
    subject,
    input: input && (
      <ToolInput input={input} subject={clipped ? undefined : argument} row={props} />
    ),
  };
}

function ReviewerLines({ row }: Pick<ToolRowProps, "row">): React.JSX.Element | null {
  if (row.toolDecision?.kind !== "blocked") return null;
  return (
    <>
      {row.toolDecision.blocks.map((block) => (
        <div key={block.denial.denialId}>
          <ReviewerDecision block={block} />
        </div>
      ))}
    </>
  );
}

// The header only needs to know when the command grows a foldable body. The tail
// subscribes to its actual text while drawn and the feed keeps the fold by row id.
function RunningTool({
  command,
  row,
}: {
  readonly command: LiveCommand;
  readonly row: ToolRowProps;
}): React.JSX.Element {
  const heading = toolRowHeadingOf(row.row);
  const invocation = useInvocation(row, heading);
  const hasOutput = useSyncExternalStore(
    command.tail.subscribe,
    () => command.tail.snapshot().endOffset > 0,
  );
  const canFold = !!invocation.input || (!command.command.outputHeld && hasOutput);
  const open = !canFold || row.density === "expanded";
  const blocked = row.row.toolDecision?.kind === "blocked";
  return (
    <RunningCommandRow
      row={command}
      argument={invocation.subject}
      output={<RunningOutput command={command} row={row} />}
      renderTranscript={(subject, output, controls) => (
        <ToolLine
          word={heading.word}
          family={heading.family}
          server={heading.server}
          originalName={heading.originalName}
          subject={subject}
          subjectTitle={invocation.subject || command.command.name}
          humanSubject={invocation.subject !== heading.argument}
          startedAt={command.command.startedAt}
          elapsed={undefined}
          failed={heading.failed}
          onToggle={canFold ? row.onDensityToggle : undefined}
          subjectRef={invocation.subjectRef}
          input={invocation.input}
          result={
            blocked ? (
              <ReviewerLines row={row.row} />
            ) : !open && command.command.outputHeld ? (
              output
            ) : !open ? (
              <RunningSummary command={command} row={row} />
            ) : null
          }
          controls={controls}
          open={open}
        >
          {output}
        </ToolLine>
      )}
    />
  );
}

function RunningSummary({
  command,
  row,
}: {
  readonly command: LiveCommand;
  readonly row: ToolRowProps;
}): React.JSX.Element {
  const { text } = useSyncExternalStore(command.tail.subscribe, command.tail.snapshot);
  const summary = toolResultLine(toolRowHeadingOf(row.row, true), text);
  return (
    <HoverLabel text={summary} textRole="visible-text">
      <span className="meridian-transcript-tool__summary">{summary}</span>
    </HoverLabel>
  );
}

function RunningOutput({
  command,
  row,
}: {
  readonly command: LiveCommand;
  readonly row: ToolRowProps;
}): React.JSX.Element {
  const { tail } = command;
  const { outputId, inputEcho } = command.command;
  const { text, endOffset, fullOutputAvailable, reading } = useSyncExternalStore(
    tail.subscribe,
    tail.snapshot,
  );
  const fullReads = useContext(FullBodyReadsContext);
  const ownerWindow = useOwnerWindow();
  const prepared = useContext(PreparedBodiesContext);
  const preparation = useMemo(
    () => prepared && new AnsiOutputPreparation(outputId, prepared, ownerWindow),
    [outputId, prepared, ownerWindow],
  );
  const revision = text.revision;
  useLayoutEffect(() => () => preparation?.release(), [preparation]);
  useLayoutEffect(() => {
    // Restoring a long opened output must share the parse queue with settled calls.
    preparation?.read(text, text.byteLength > COMMAND_OUTPUT_TAIL_BYTES ? "band" : "view", {
      endOffset,
      revision,
      inputEcho,
    });
  }, [preparation, text, revision, endOffset, inputEcho]);
  const opened = row.outputOpening?.isOpened;
  const complete = text.byteLength === endOffset;
  const available = fullOutputAvailable && fullReads !== undefined;
  useLayoutEffect(() => {
    if (opened && reading === "rest" && fullOutputAvailable) {
      tail.open((end, signal) => readCommandOutput(fullReads, outputId, end, signal));
    }
  }, [opened, tail, fullReads, outputId, reading, complete, fullOutputAvailable]);
  const copy = useClipboardCopy(async () => {
    // Snapshot the press before another append changes the text handle.
    const source = tail.snapshot();
    const whole =
      source.text.byteLength === source.endOffset
        ? source.text.slice(0)
        : await readCommandOutput(fullReads, outputId, source.endOffset);
    return { text: await withoutResidualEscapesInPieces(publishedTextOf(whole), ownerWindow) };
  });
  const opening = row.outputOpening && {
    isOpened: opened === true && complete,
    missingPrefix: complete ? undefined : available ? reading : ("unavailable" as const),
    open: () => {
      row.outputOpening?.open();
      tail.open((end, signal) => readCommandOutput(fullReads, outputId, end, signal));
    },
  };
  if (endOffset === 0) return <span>Waiting for output…</span>;
  return (
    <div className="meridian-tool-card__payload">
      <AnsiOutput
        opening={opening}
        className="meridian-transcript-tool__tail"
        rowKey={row.row.id}
        outputId={outputId}
        holdSelection={tail.holdSelection}
        liveByteLength={endOffset}
      />
      {complete || available ? (
        <span
          className={
            copy.status === "rest" ? "meridian-transcript-row-layout__revealed" : undefined
          }
        >
          <CopyButton look="action" label="Copy output" clipboardCopy={copy} />
        </span>
      ) : null}
    </div>
  );
}

async function readCommandOutput(
  reads: FullBodyReads | undefined,
  outputId: LiveCommand["command"]["outputId"],
  endOffset: number,
  signal?: AbortSignal,
): Promise<string> {
  if (!reads) throw new Error("Output unavailable");
  const reply = await reads.readFullBody({ kind: "runningCommand", outputId, endOffset }, signal);
  if (reply.status === "refused") throw new RefusalError(reply.refusal);
  if (reply.value.status === "unavailable") throw new Error("Output unavailable");
  return reply.value.body;
}
