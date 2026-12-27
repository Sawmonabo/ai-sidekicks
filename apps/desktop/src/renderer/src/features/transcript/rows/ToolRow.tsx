import { useContext, useLayoutEffect, useMemo, useSyncExternalStore } from "react";
import { COMMAND_OUTPUT_TAIL_BYTES } from "@ai-sidekicks/contracts/command";
import type { TranscriptFile } from "@ai-sidekicks/contracts/transcript/path";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { useWorkspaceOpen } from "#renderer/components/Markdown/hooks/useWorkspaceOpen.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { RunningCommandRow } from "#renderer/components/RunningCommandRow/RunningCommandRow.js";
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
import { opensCommand, RunningCommandsContext } from "#renderer/store/session/commands.js";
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
import { toolArguments } from "./tool-arguments.js";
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
  if (running !== undefined) return <RunningTool command={running} row={props} />;
  return <ProviderToolRow {...props} />;
}

function ProviderToolRow(props: ToolRowProps): React.JSX.Element {
  const { row, liveText } = props;
  const heading = toolRowHeadingOf(row, props.isChanging);
  const { word, file, argument, failed, exit, outcome } = heading;
  const workspace = useContext(WorkspaceFiles);
  const toggles = useContext(RowToggleContext);
  const patchCall = workspace?.isProject ? heading.patchCall : undefined;
  const originalName = heading.originalName === word ? undefined : heading.originalName;
  const invocation = useInvocation(props, argument);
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
  const hasDetails = (hasOutput && (!short || !!outcome)) || !!patchCall;
  const open = !hasDetails || props.density === "expanded";
  const summary =
    failed || !open || outcome !== undefined || !hasOutput ? toolResultLine(heading, output) : "";
  const body =
    open && hasOutput && !(failed && short && !outcome) ? (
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
      subject={file ? <ToolFile file={file} label={argument} cell={heading.cell} /> : argument}
      subjectTitle={argument}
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
      {...invocation}
      patches={changes}
      result={reason ?? body}
    >
      {hasReason ? body : null}
      {canCopy ? <CopyButton look="action" label="Copy output" clipboardCopy={copy} /> : null}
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

// An invocation identical to its heading still needs the whole line if the heading clips it.
function useInvocation(props: ToolRowProps, argument: string) {
  const { row } = props;
  const input = useMemo(() => toolArguments(row), [row]);
  const { subjectLine, clipped } = useClippedSubject(
    argument,
    input?.kind === "text" && input.text === argument,
  );
  return {
    subjectRef: subjectLine,
    input: input && (
      <ToolInput input={input} subject={clipped ? undefined : argument} row={props} />
    ),
  };
}

function ToolFile({
  file,
  label,
  cell,
}: {
  readonly file: TranscriptFile;
  readonly label: string;
  readonly cell: string | undefined;
}): React.JSX.Element {
  const files = useContext(WorkspaceFiles);
  const open = files?.open;
  const { run, refusal } = useWorkspaceOpen(files ?? WorkspaceFiles, file.path);
  const separator = Math.max(file.path.lastIndexOf("/"), file.path.lastIndexOf("\\")) + 1;
  const path = (
    <>
      <bdi dir="rtl" className="meridian-tool-card__directory" data-hover-label-overflow="">
        <bdi dir="ltr">{label.slice(0, separator)}</bdi>
      </bdi>
      <bdi className="meridian-tool-card__filename">{label.slice(separator)}</bdi>
      {cell && <Chip mono label={cell} />}
    </>
  );
  return open ? (
    <>
      <button
        className="meridian-tool-card__path"
        type="button"
        data-copy-as-text=""
        aria-label={`Open ${[label, cell].filter(Boolean).join(" ")}`}
        onClick={(event) => {
          event.stopPropagation();
          run((signal) => open(file, signal));
        }}
      >
        {path}
      </button>
      {refusal && (
        <span data-copy-excluded="">
          <InlineRefusal {...refusal} />
        </span>
      )}
    </>
  ) : (
    <span className="meridian-tool-card__path">{path}</span>
  );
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
  const invocation = useInvocation(row, heading.argument);
  const canFold = useSyncExternalStore(command.tail.subscribe, () => {
    const { text, endOffset } = command.tail.snapshot();
    return !command.command.outputHeld && (text.byteLength < endOffset || !isShortToolOutput(text));
  });
  const open = row.density === "expanded";
  const blocked = row.row.toolDecision?.kind === "blocked";
  return (
    <RunningCommandRow
      row={command}
      argument={heading.argument}
      output={<RunningOutput command={command} row={row} />}
      renderTranscript={(subject, output, controls) => (
        <ToolLine
          word={heading.word}
          family={heading.family}
          server={heading.server}
          originalName={heading.originalName}
          subject={subject}
          subjectTitle={command.command.name}
          startedAt={command.command.startedAt}
          elapsed={undefined}
          failed={heading.failed}
          onToggle={canFold ? row.onDensityToggle : undefined}
          {...invocation}
          result={
            blocked ? (
              <ReviewerLines row={row.row} />
            ) : canFold && !open ? (
              <RunningSummary command={command} row={row} />
            ) : null
          }
          controls={controls}
          open={!canFold || open}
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
  const summary = toolResultLine(toolRowHeadingOf(row.row), text);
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
    <>
      <AnsiOutput
        opening={opening}
        className="meridian-transcript-tool__tail"
        rowKey={row.row.id}
        outputId={outputId}
        holdSelection={tail.holdSelection}
        liveByteLength={endOffset}
      />
      {complete || available ? (
        <CopyButton look="action" label="Copy output" clipboardCopy={copy} />
      ) : null}
    </>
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
