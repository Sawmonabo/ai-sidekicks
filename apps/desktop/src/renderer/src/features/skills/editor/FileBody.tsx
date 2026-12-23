import { useCallback, useState } from "react";
import type { SkillId } from "@ai-sidekicks/contracts/skill";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { formatByteQuantity, formatCount } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { DraftFile } from "./draft.js";

/** Read the selected file by its original path, never treating a partial result as editable. */
export function FileBody(props: {
  readonly skillId: SkillId | undefined;
  readonly file: DraftFile;
  readonly isReadOnly: boolean;
  readonly onEdit: (initial: string, text: string) => void;
}): React.JSX.Element {
  const { file, skillId, isReadOnly, onEdit } = props;
  const { originalPath, path } = file;
  const bridge = usePlatformBridge();
  const clock = useClock();
  const [heldText] = useState(file.edit?.initial);
  const read = useCallback(
    (signal: AbortSignal) => {
      if (skillId === undefined || originalPath === undefined) {
        throw new Error("A new file has no body on disk.");
      }
      return callDaemon(
        bridge,
        "skill.file.read",
        {
          skillId,
          path: originalPath,
          // Leave room for the decoded text, the editable copy and the browser's undo history.
          maxBytes: Math.floor(bridge.app.physicalMemoryBytes / 2048),
        },
        { signal },
      );
    },
    [bridge, originalPath, skillId],
  );
  const { reply, retry } = useDaemonRead(
    file.readable && originalPath !== undefined && heldText === undefined ? read : undefined,
  );
  const isCode = /\.(sh|bash|zsh|yaml|yml|json|js|ts|py|rb|toml|sql)$/i.test(path);
  const result = reply?.status === "served" ? reply.value : undefined;
  const isPartial = result !== undefined && result.shownBytes < result.size;
  const isUnreadable =
    !file.readable ||
    (reply?.status === "refused" &&
      (reply.refusal.code === "skill.notUtf8" || reply.refusal.code === "skill.fileUnreadable"));
  const initial = heldText ?? result?.content ?? "";
  return (
    <div className="meridian-skills-body">
      <div className="meridian-skills-inline">
        <code>{path}</code>
        <span className="meridian-skills-note">
          {isUnreadable ? formatByteQuantity(file.size).text : isCode ? "Code" : "Text"}
        </span>
      </div>
      {!file.readable ? (
        <p>This file can’t be read as text.</p>
      ) : reply?.status === "refused" ? (
        <CatalogFailure words={reply.refusal.detail} retry={retry} />
      ) : originalPath !== undefined && result === undefined && heldText === undefined ? (
        <LoadingNotice clock={clock} title="Loading…" />
      ) : (
        <>
          {isPartial && (
            <span className="meridian-skills-note">
              Read-only · Showing {formatCount(result.shownBytes)} of {formatCount(result.size)}{" "}
              bytes.
            </span>
          )}
          <TextBox
            rows={14}
            className={
              isCode
                ? "meridian-form__input meridian-skills-text meridian-skills-code"
                : "meridian-form__input meridian-skills-text"
            }
            aria-label={path}
            value={file.edit?.text ?? initial}
            readOnly={isReadOnly || isPartial}
            spellCheck={false}
            onChange={(event) => onEdit(initial, event.currentTarget.value)}
          />
        </>
      )}
    </div>
  );
}
