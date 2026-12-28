import { useContext } from "react";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { joinIntoPieces } from "#renderer/lib/text/pieces.js";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { WebLink } from "#renderer/components/Markdown/WebLink.js";
import { CopyButton } from "#renderer/components/CopyButton/CopyButton.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionDirectory } from "#renderer/store/session/directory/useSessionDirectory.js";
import { FullBodyReadsContext } from "./full-body-reads.js";
import { isExternalEvent } from "../window/session-tools.js";
import { RequestLink } from "./RequestLink.js";
import { ToolOutput } from "./bodies/ToolOutput.js";
import { OutputHeightCut } from "./bodies/OutputHeightCut.js";
import type { ToolRowProps } from "./card-props.js";
import { useClippedSubject } from "./hooks/useClippedSubject.js";
import {
  sessionTaskAnswerStart,
  sessionToolLines,
  sessionToolOpen,
  sessionToolReading,
} from "./session-tool.js";
import { toolRowHeadingOf } from "./tool-heading.js";
import { ToolInput } from "./ToolInput.js";
import { ToolLine } from "./ToolLine.js";
import "./SessionToolRow.css";

/** A session tool's input, its result and the details revealed by its disclosure. */
export function SessionToolRow(props: ToolRowProps): React.JSX.Element {
  const { row } = props;
  const { message, waiting } = row.sessionTool!;
  const { originalName, elapsed, startedAt, outcome } = toolRowHeadingOf(row, props.isChanging);
  const clockLocale = useClockLocale();
  const external = message !== undefined && isExternalEvent(message);
  const directory = useSessionDirectory(
    sessionDirectoryFeedFor(usePlatformBridge()),
    waiting !== undefined ||
      (message !== undefined && !external && message.content?.kind !== "reminder"),
  );
  const reading = sessionToolReading(row, directory, clockLocale);
  const { word, subject, result, body = "", failed, files, reply } = reading;
  const webhook = message?.content?.kind === "webhook" ? message.content : undefined;
  const update = message?.content?.kind === "requestUpdate" ? message.content : undefined;
  const inlineMessage =
    !external &&
    message !== undefined &&
    message.content?.kind !== "wakeUp" &&
    !(word === "SessionStart" && failed);
  const { subjectLine, clipped } = useClippedSubject(subject, inlineMessage);
  const fullRequest = reply && (clipped || reply.request.includes("\n")) ? reply.request : "";
  const fullReads = useContext(FullBodyReadsContext);
  const start = sessionTaskAnswerStart(row);
  const large = start !== undefined && row.content?.status === "large";
  const unavailable =
    start !== undefined &&
    row.content?.status === "unavailable" &&
    row.content.reason !== "absent" &&
    !failed;
  const canCopy =
    row.sessionTool?.call?.taskAnswerStart === undefined ||
    (!large && (failed || outcome !== undefined)) ||
    (start !== undefined &&
      (row.content?.status === "available" || (large && fullReads !== undefined)));
  const answer = word === "SessionAsk" || (word === "SessionWait" && result !== "Waiting");
  const multiline = (answer || !!reply) && reading.body !== undefined;
  const expandable =
    multiline ||
    large ||
    unavailable ||
    files.length > 0 ||
    fullRequest !== "" ||
    (body !== "" && (reply !== undefined || !inlineMessage || clipped || body.includes("\n")));
  // A one-line answer has no disclosure. It still owns a copy action.
  const singleAnswer = answer && canCopy && result !== "" && !expandable;
  const open =
    singleAnswer ||
    ((expandable || !!reply) && sessionToolOpen(row, props.density === "collapsed"));
  const resultWithBody =
    multiline || (result !== "" && (answer || word === "SessionRead" || reply !== undefined));
  const copy = useClipboardCopy(() => {
    if (start !== undefined && row.toolResult && large && fullReads) {
      return fullReads.readFullBody(row.toolResult.id).then((answer) => {
        if (answer.status === "refused") throw new RefusalError(answer.refusal);
        if (answer.value.status === "unavailable") throw new Error("Output unavailable");
        const text = answer.value.body.slice(start);
        return { text: joinIntoPieces(outcome === undefined ? [text] : [outcome, "\n", text]) };
      });
    }
    if (external) return { text: [word, subject, result, body].filter(Boolean).join("\n") };
    if (reply)
      return { text: [reply.firstLine, ...(reading.body === undefined ? [] : [body])].join("\n") };
    if (answer || word === "SessionRead")
      return { text: [...sessionToolLines(reading), ...files].join("\n") };
    return {
      text: [failed || resultWithBody ? result : "", body, ...files].filter(Boolean).join("\n"),
    };
  });
  return (
    <ToolLine
      word={word}
      family="session"
      server={undefined}
      originalName={originalName}
      subject={update ? <RequestLink request={update.request} label={subject} /> : subject}
      subjectRef={subjectLine}
      subjectTitle={subject}
      isSession
      isQuiet={
        waiting !== undefined ||
        (message !== undefined && message.sourceSessionId !== row.sessionId)
      }
      elapsed={elapsed}
      startedAt={startedAt}
      failed={failed}
      open={open}
      input={
        fullRequest === "" ? null : (
          <ToolInput input={{ kind: "text", text: fullRequest }} row={props} />
        )
      }
      onToggle={expandable ? props.onDensityToggle : undefined}
      result={
        resultWithBody ? (
          <OutputHeightCut
            opening={props.outputOpening}
            rowKey={row.id}
            className="meridian-transcript-session-tool__result"
          >
            {sessionToolLines(reading, open).join("\n")}
          </OutputHeightCut>
        ) : (
          result
        )
      }
    >
      {large || unavailable ? (
        <ToolOutput
          content={row.content}
          sourceId={row.id}
          largeBodyId={row.toolResult?.id}
          footnotes={props.footnotes}
          label="Answer"
          opening={props.outputOpening}
        />
      ) : resultWithBody || body === "" ? null : (
        <OutputHeightCut
          opening={props.outputOpening}
          rowKey={row.id}
          className="meridian-transcript-session-tool__body"
        >
          {webhook ? (
            <>
              {webhook.body}
              {webhook.link ? (
                <>
                  {"\n"}
                  <WebLink address={webhook.link} labelText={webhook.link} isOutput>
                    {webhook.link}
                  </WebLink>
                </>
              ) : null}
            </>
          ) : (
            body
          )}
        </OutputHeightCut>
      )}
      {files.length === 0 ? null : (
        <div className="meridian-transcript-session-tool__files">
          {files.map((path, index) => (
            <Chip key={index + path} label={path} mono glyph="paperclip" />
          ))}
        </div>
      )}
      {canCopy ? <CopyButton look="action" label="Copy output" clipboardCopy={copy} /> : null}
    </ToolLine>
  );
}
