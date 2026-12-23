import "./ToolRow.css";

import { useContext, useId, useState } from "react";
import { RunningCommandRow } from "#renderer/components/RunningCommandRow/RunningCommandRow.js";
import type { LiveCommand } from "#renderer/lib/running-command.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { opensCommand, RunningCommandsContext } from "#renderer/store/session/commands.js";

import type { ToolActivityPayload } from "@ai-sidekicks/contracts/event/declared-variants";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { WorkspaceFiles } from "#renderer/components/Markdown/WorkspaceFile.js";
import { joinIntoPieces } from "#renderer/lib/text/pieces.js";
import { inlineCardRegistry } from "#renderer/registries/inline-cards/registry.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { projectedPayload } from "#renderer/store/session/events/wire-payload.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import {
  TranscriptRowLayout,
  type TranscriptRowLayoutProps,
  hueStepOf,
} from "../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { describeRowKind, isFoldableCall, toolMark } from "./kind.js";
import type { ToolRowProps } from "./card-props.js";
import { SessionToolRow } from "./SessionToolRow.js";
import { ToolOutput } from "./bodies/ToolOutput.js";
import { toolRowHeadingOf } from "./tool-heading.js";

/** A tool-call row: the row kind's glyph and label around its declared arguments and result. */
export function ToolRow(props: ToolRowProps): React.JSX.Element {
  if (props.row.sessionTool !== undefined) return <SessionToolRow {...props} />;
  return <ProviderToolRow {...props} />;
}

function ProviderToolRow(props: ToolRowProps): React.JSX.Element {
  const kind = describeRowKind("tool-call");
  const { row } = props;
  const [showsArguments, setShowsArguments] = useState(false);
  const heading = toolRowHeadingOf(row);
  const { word, server, file, argument } = heading;
  const files = useContext(WorkspaceFiles);
  const mark = toolMark(word);
  const input = projectedPayload(row) as unknown as ToolActivityPayload;
  const result = row.toolResult?.payload ?? input;
  const call = result.toolCallId;
  const patches =
    call && (result.omittedPatches?.length || row.omittedPatches?.length) ? call : undefined;
  const separator = file
    ? Math.max(file.path.lastIndexOf("/"), file.path.lastIndexOf("\\")) + 1
    : 0;
  const output =
    props.liveText ?? (row.content?.status === "available" ? row.content.body : undefined);
  const copy = useClipboardCopy(() => ({ text: joinIntoPieces(output?.chunks() ?? []) }));
  const isFoldable = isFoldableCall(props.row, props.liveText !== undefined);
  const isOpen = isFoldable && props.density === "expanded";
  const onDensityToggle = props.onDensityToggle;
  // The chevron carries no words of its own: it is named by the tool's name beside it.
  const nameId = useId();
  const running = useContext(RunningCommandsContext)?.rows.find(
    ({ command }) => props.row.commandEnd === undefined && opensCommand(props.row, command),
  );
  if (running !== undefined) {
    return (
      <RunningTool
        command={running}
        agentHueStep={hueStepOf(props.agentHue)}
        occurredAtIso={props.row.timestamp}
        authorLabel={props.row.actor ?? kind.label}
      />
    );
  }

  const title = [word, server, argument].filter(Boolean).join(" ");
  return (
    <TranscriptRowLayout
      agentHueStep={hueStepOf(props.agentHue)}
      occurredAtIso={row.timestamp}
      authorLabel={row.actor ?? kind.label}
      footer={
        isOpen && output && !patches ? (
          <CopyButton label="Copy output" clipboardCopy={copy} />
        ) : undefined
      }
    >
      <div className="meridian-tool-card">
        <span className="meridian-tool-card__mark" style={{ color: mark.color }}>
          <Glyph name={mark.glyph} />
        </span>
        <div className="meridian-tool-card__header" title={title}>
          <span id={nameId} className="meridian-tool-card__name" title={input.toolName}>
            {word}
            {server === undefined ? null : ` · ${server}`}
          </span>
          {file && files ? (
            <button
              className="meridian-tool-card__path"
              type="button"
              title={argument}
              aria-label={`Open ${argument}`}
              onClick={(event) => {
                event.stopPropagation();
                void files.open(file, true);
              }}
            >
              <bdi dir="rtl" className="meridian-tool-card__directory">
                <bdi dir="ltr">{argument.slice(0, separator)}</bdi>
              </bdi>
              <bdi className="meridian-tool-card__filename">{argument.slice(separator)}</bdi>
            </button>
          ) : (
            <span className="meridian-tool-card__subject">{argument}</span>
          )}
          {heading.elapsed === undefined ? null : (
            <span className="meridian-tool-card__elapsed">
              <WireFigure value={heading.elapsed} />
            </span>
          )}
          {heading.failed ? (
            <span className="meridian-tool-card__failure">
              <Glyph name="alert" title="Failed" />
              <span>Failed</span>
            </span>
          ) : null}
          {isFoldable && onDensityToggle ? (
            <button
              type="button"
              className="meridian-tool-card__disclosure meridian-transcript-row-layout__revealed"
              aria-expanded={isOpen}
              aria-labelledby={nameId}
              onClick={onDensityToggle}
            >
              <Glyph name={isOpen ? "chevron-down" : "chevron-right"} />
            </button>
          ) : null}
        </div>
        {isOpen ? (
          <div className="meridian-tool-card__result">
            {patches ? (
              inlineCardRegistry.render(
                {
                  kind: "patches",
                  sessionId: row.sessionId,
                  toolCallId: patches,
                },
                row.id,
              )
            ) : (
              <ToolOutput
                content={row.content}
                liveText={props.liveText}
                sourceId={row.id}
                largeBodyId={row.toolResult?.id}
                footnotes={props.footnotes}
                label={`Output of ${word}`}
                opening={props.outputOpening}
                holdRowInPlace={props.holdRowInPlace}
              />
            )}
            {row.toolResult?.arguments?.status === "available" ? (
              <details
                className="meridian-tool-card__arguments"
                onToggle={(event) => setShowsArguments(event.currentTarget.open)}
              >
                <summary>{input.toolName}</summary>
                {showsArguments ? <pre>{row.toolResult.arguments.body.slice(0)}</pre> : null}
              </details>
            ) : null}
          </div>
        ) : null}
      </div>
    </TranscriptRowLayout>
  );
}

// Only a tool that is still running needs a clock for its elapsed time.
function RunningTool(
  props: Pick<TranscriptRowLayoutProps, "agentHueStep" | "occurredAtIso" | "authorLabel"> & {
    readonly command: LiveCommand;
  },
): React.JSX.Element {
  const { command, ...layout } = props;
  const clock = useClock();
  const locale = useClockLocale();
  return (
    <TranscriptRowLayout {...layout}>
      <RunningCommandRow row={command} clock={clock} locale={locale} />
    </TranscriptRowLayout>
  );
}
