import { Chip } from "#renderer/components/Chip/Chip.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { formatToolDuration } from "#renderer/lib/wire/figures.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { OutputHeightCut } from "./bodies/OutputHeightCut.js";
import type { ToolRowProps } from "./card-props.js";
import { useClippedSubject } from "./hooks/useClippedSubject.js";
import { sessionToolOpen, sessionToolReading } from "./session-tool.js";
import { ToolInput } from "./ToolInput.js";
import { ToolLine } from "./ToolLine.js";
import "./SessionToolRow.css";

/** A session tool's input, its result and the details revealed by its disclosure. */
export function SessionToolRow(props: ToolRowProps): React.JSX.Element {
  const { row } = props;
  const { message, durationMs, waiting } = row.sessionTool!;
  const clockLocale = useClockLocale();
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(usePlatformBridge()),
    message !== undefined && message.content?.kind !== "reminder",
  );
  const peerName =
    message?.sourceSessionId === row.sessionId ? message.targetName : message?.sourceName;
  const peerId =
    message?.sourceSessionId === row.sessionId ? message.targetSessionId : message?.sourceSessionId;
  const shared =
    directory.status === "served" &&
    directory.sessions.some((entry) => entry.name === peerName && entry.sessionId !== peerId);
  const { word, subject, result, body, failed, files, reply } = sessionToolReading(
    row,
    shared,
    clockLocale,
  );
  const inlineMessage = message !== undefined && message.content?.kind !== "wakeUp";
  const { subjectLine, clipped } = useClippedSubject(subject, inlineMessage);
  const fullRequest = reply && (clipped || reply.request.includes("\n")) ? reply.request : "";
  const expandable =
    files.length > 0 ||
    fullRequest !== "" ||
    (body !== "" && (reply !== undefined || !inlineMessage || clipped || body.includes("\n")));
  const open = (expandable || !!reply) && sessionToolOpen(row, props.density === "collapsed");
  const copy = useClipboardCopy(() => {
    if (reply) return { text: [reply.firstLine, body].filter(Boolean).join("\n") };
    const includesFirstLine =
      word === "SessionRead" || word === "SessionAsk" || word === "SessionWait";
    return { text: [includesFirstLine ? result : "", body, ...files].filter(Boolean).join("\n") };
  });
  return (
    <ToolLine
      word={word}
      subject={subject}
      subjectRef={subjectLine}
      subjectTitle={subject}
      isSession
      isQuiet={
        waiting !== undefined ||
        (message !== undefined && message.sourceSessionId !== row.sessionId)
      }
      elapsed={durationMs === undefined ? undefined : formatToolDuration(durationMs)}
      failed={failed}
      open={open}
      onToggle={expandable ? props.onDensityToggle : undefined}
      result={result}
    >
      {body === "" ? null : (
        <OutputHeightCut
          opening={props.outputOpening}
          rowKey={row.id}
          className="meridian-transcript-session-tool__body"
        >
          {body}
        </OutputHeightCut>
      )}
      {fullRequest === "" ? null : <ToolInput name={word} input={fullRequest} />}
      {files.length === 0 ? null : (
        <div className="meridian-transcript-session-tool__files">
          {files.map((path, index) => (
            <Chip key={index + path} label={path} mono glyph="paperclip" />
          ))}
        </div>
      )}
      <CopyButton look="action" label="Copy output" clipboardCopy={copy} />
    </ToolLine>
  );
}
