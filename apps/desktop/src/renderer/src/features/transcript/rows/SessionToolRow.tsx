import { useClippedSubject } from "./hooks/useClippedSubject.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { formatDuration } from "#renderer/lib/wire/figures.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import {
  hueStepOf,
  TranscriptRowLayout,
} from "../components/TranscriptRowLayout/TranscriptRowLayout.js";
import { OutputHeightCut } from "./bodies/OutputHeightCut.js";
import { sessionToolOpen, sessionToolReading } from "./session-tool.js";
import type { ToolRowProps } from "./card-props.js";
import "./SessionToolRow.css";

/** One session tool's input, its result and the details revealed by its disclosure. */
export function SessionToolRow(props: ToolRowProps): React.JSX.Element {
  const { row } = props;
  const { message, durationMs } = row.sessionTool!;
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(usePlatformBridge()),
    message !== undefined,
  );
  const peerName =
    message?.sourceSessionId === row.sessionId ? message.targetName : message?.sourceName;
  const peerId =
    message?.sourceSessionId === row.sessionId ? message.targetSessionId : message?.sourceSessionId;
  const shared =
    directory.status === "served" &&
    directory.sessions.some((entry) => entry.name === peerName && entry.sessionId !== peerId);
  const { word, subject, result, body, failed, files } = sessionToolReading(row, shared);
  const { subjectLine, clipped } = useClippedSubject(subject, message !== undefined);
  const expandable =
    files.length > 0 || (body !== "" && (message === undefined || clipped || body.includes("\n")));
  const open = expandable && sessionToolOpen(row, props.density === "collapsed");
  const copy = useClipboardCopy(() => ({ text: [body, ...files].join("\n") }));
  return (
    <TranscriptRowLayout
      agentHueStep={hueStepOf(props.agentHue)}
      occurredAtIso={row.timestamp}
      authorLabel={row.actor ?? "Tool"}
      footer={open ? <CopyButton label="Copy output" clipboardCopy={copy} /> : undefined}
    >
      <div
        className="meridian-transcript-session-tool"
        data-failed={failed || undefined}
        data-faint={
          row.sessionTool?.waiting !== undefined ||
          (message !== undefined && message.sourceSessionId !== row.sessionId) ||
          undefined
        }
      >
        <span className="meridian-transcript-session-tool__icon">
          <Glyph name="sessions" />
        </span>
        <div className="meridian-transcript-session-tool__heading">
          <span>{word}</span>
          <span className="meridian-transcript-session-tool__subject" ref={subjectLine}>
            {subject}
          </span>
          {durationMs === undefined ? null : <span>{formatDuration(durationMs)}</span>}
          {failed ? <Glyph name="alert" title="Failed" /> : null}
          {expandable ? (
            <button
              className="meridian-tool-card__disclosure"
              type="button"
              aria-expanded={open}
              aria-label={word}
              onClick={props.onDensityToggle}
            >
              <Glyph name={open ? "chevron-down" : "chevron-right"} />
            </button>
          ) : null}
        </div>
        {result === "" ? null : (
          <div className="meridian-transcript-session-tool__result">{result}</div>
        )}
        {open ? (
          <div className="meridian-transcript-session-tool__details">
            {body === "" ? null : (
              <OutputHeightCut
                opening={props.outputOpening}
                rowKey={row.id}
                className="meridian-transcript-session-tool__body"
              >
                {body}
              </OutputHeightCut>
            )}
            {files.map((path, index) => (
              <Chip key={index + path} label={path} mono glyph="paperclip" />
            ))}
          </div>
        ) : null}
      </div>
    </TranscriptRowLayout>
  );
}
