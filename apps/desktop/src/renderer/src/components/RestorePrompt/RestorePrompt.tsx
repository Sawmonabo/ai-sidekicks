import { useConversationLock } from "#renderer/hooks/useConversationLock.js";
import type { SessionRestorePreviewResponse } from "@ai-sidekicks/contracts/session/restore";
import type { RestoreReading } from "#renderer/lib/restore.js";
import { quantity } from "#renderer/lib/wire/figures.js";
import { AnnouncedLine } from "../AnnouncedLine/AnnouncedLine.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { previewWords, stopWords } from "./preview.js";
import "./RestorePrompt.css";

/** The owner supplies the current reading and answers only that specific question. */
export interface RestorePromptProps {
  readonly reading: RestoreReading;
  /** A conversation asks under the message and shows an edit in its bubble. */
  readonly isOnMessage?: boolean;
  readonly sessionName: (sessionId: string) => string;
  readonly onInclude: (checked: boolean) => void;
  readonly onCancel: () => void;
  readonly onConfirm: () => void;
}

/** In-place undo, edit and restart agreement. No files or processes change on dismissal. */
export function RestorePrompt(props: RestorePromptProps): React.JSX.Element | null {
  const { reading, onCancel, onConfirm } = props;
  const locked = useConversationLock() !== undefined;
  const { question, phase, failure } = reading;
  const failed =
    failure === undefined ? null : (
      <AnnouncedLine
        element="div"
        className="meridian-restore__failure"
        politeness="assertive"
        words={failure}
      />
    );
  if (question === undefined || phase === "failed") {
    return failed;
  }
  if (reading.checkReceipt !== undefined) {
    return (
      <div className="meridian-restore__actions">
        {failed ?? <AnnouncedLine element="div" politeness="polite" words="Undo in progress" />}
        <button
          type="button"
          className="meridian-disclosure-trigger"
          onClick={reading.checkReceipt}
        >
          Check undo
        </button>
      </div>
    );
  }
  const { preview, request } = question;
  const editing = phase === "editing";
  const busy = phase === "restoring";
  const grouped = preview.undoneTogether.length > 1;
  const stops = stopWords(request.stops, grouped, preview.cannotResume);
  const action =
    request.target.kind === "bringBack"
      ? "Undo bring back"
      : request.scope === "files"
        ? "Restore files"
        : "Undo";
  const count = preview.undoneMessageCount;
  const title = editing
    ? `Editing… · ${quantity(count, "message")} will be undone`
    : grouped
      ? `Undo ${quantity(preview.undoneTogether.length, "message")}?`
      : `${action}?`;
  const groupWords = grouped
    ? stops.length > 0 || reading.edit
      ? "They undo together"
      : "They undo together and return to the draft"
    : undefined;
  const explanation = [
    groupWords,
    question.hasDraft ? "Add to the current draft" : undefined,
    grouped || preview.openingWords === undefined
      ? undefined
      : request.target.kind === "afterTurn"
        ? `Back to after ${preview.openingWords}`
        : `Back to before ${preview.openingWords}`,
    stops,
  ]
    .filter(Boolean)
    .join(" · ");
  const shared = preview.alsoChangedBy;
  const paths = new Set(shared.flatMap((other) => other.paths));
  return (
    <div
      className={
        props.isOnMessage ? "meridian-restore meridian-restore--message" : "meridian-restore"
      }
      data-editing={editing}
      aria-busy={busy}
      onKeyDown={(event) => {
        if (event.key === "Escape" && !editing) {
          event.preventDefault();
          event.stopPropagation();
          onCancel();
        }
      }}
    >
      <AnnouncedLine
        element="div"
        className="meridian-restore__title"
        words={title}
        politeness="polite"
      />
      {editing || explanation.length === 0 ? null : (
        <AnnouncedLine
          element="div"
          words={explanation}
          politeness="polite"
          attempt={request.stops}
        />
      )}
      <RestoreCounts preview={preview} />
      {paths.size === 0 ? null : (
        <HoverLabel
          text={shared
            .flatMap(({ paths, sessionId }) =>
              paths.map((path) => `${path} · also changed by ${props.sessionName(sessionId)}`),
            )
            .join("\n")}
          textRole="description"
        >
          <label>
            <input
              type="checkbox"
              disabled={busy || locked}
              checked={request.includeAlsoChanged.length > 0}
              onChange={(event) => props.onInclude(event.currentTarget.checked)}
            />
            Include the {quantity(paths.size, "file")} also changed by{" "}
            {shared.map(({ sessionId }) => props.sessionName(sessionId)).join(", ")}
          </label>
        </HoverLabel>
      )}
      {failed}
      {editing ? null : (
        <div className="meridian-restore__actions">
          <button
            type="button"
            disabled={busy}
            className={
              props.isOnMessage
                ? "meridian-action-button meridian-action-button--compact meridian-action-button--outline"
                : "meridian-disclosure-trigger"
            }
            onClick={onCancel}
          >
            Cancel
          </button>
          <button
            type="button"
            disabled={busy || locked}
            className={`meridian-action-button meridian-action-button--compact ${props.isOnMessage ? "meridian-accent-fill" : "meridian-action-button--raised"}`}
            onClick={onConfirm}
          >
            {action}
          </button>
        </div>
      )}
    </div>
  );
}

/** Shared file count and the commands, turns and skipped paths a dry run could not restore. */
export function RestoreCounts({
  preview,
}: {
  readonly preview: SessionRestorePreviewResponse;
}): React.JSX.Element {
  const words = previewWords(preview);
  return (
    <>
      {words.count.length === 0 ? null : (
        <HoverLabel text={words.details} textRole="description">
          <span className="meridian-restore__count" tabIndex={words.details ? 0 : undefined}>
            {words.count}
          </span>
        </HoverLabel>
      )}
      {words.quiet.length === 0 ? null : (
        <div className="meridian-restore__quiet">{words.quiet}</div>
      )}
    </>
  );
}
