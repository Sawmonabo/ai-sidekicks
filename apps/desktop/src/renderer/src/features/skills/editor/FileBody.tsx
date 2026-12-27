import { Activity, useCallback, useState } from "react";
import type { SkillId } from "@ai-sidekicks/contracts/skill";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { MarkdownField } from "#renderer/components/Markdown/MarkdownField.js";
import { TextBox } from "#renderer/components/TextBox/TextBox.js";
import { formatByteQuantity, formatCount } from "#renderer/lib/wire/figures.js";
import { useDaemonRead } from "#renderer/services/daemon/hooks/useDaemonRead.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useCodeSpanReader } from "#renderer/services/highlight/hooks/useCodeSpanReader.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { DraftFile } from "./draft.js";

/** Read the selected file by its original path, never treating a partial result as editable. */
export function FileBody(props: {
  readonly hasServiceAnswered: boolean;
  readonly skillId: SkillId | undefined;
  readonly file: DraftFile;
  readonly isReadOnly: boolean;
  readonly onEdit: (initial: string, text: string) => void;
}): React.JSX.Element {
  const { file, skillId, isReadOnly, onEdit } = props;
  const { originalPath, path } = file;
  const bridge = usePlatformBridge();
  const clock = useClock();
  const codeSpanReader = useCodeSpanReader();
  const [heldText, setHeldText] = useState(file.edit?.initial);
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
    props.hasServiceAnswered &&
      file.readable &&
      originalPath !== undefined &&
      heldText === undefined
      ? read
      : undefined,
  );
  const isCode = /\.(sh|bash|zsh|yaml|yml|json|js|ts|py|rb|toml|sql)$/i.test(path);
  const isMarkdown = /\.(md|markdown)$/i.test(path);
  const result = reply?.status === "served" ? reply.value : undefined;
  const isPartial = result !== undefined && result.shownBytes < result.size;
  const isUnreadable =
    !file.readable ||
    (reply?.status === "refused" &&
      (reply.refusal.code === "skill.notUtf8" || reply.refusal.code === "skill.fileUnreadable"));
  const heading = (
    <div className="meridian-skills-inline">
      <code>{path}</code>
      <span className="meridian-skills-note">
        {isUnreadable ? formatByteQuantity(file.size).text : isCode ? "Code" : "Text"}
      </span>
    </div>
  );
  const initial = heldText ?? result?.content ?? (originalPath === undefined ? "" : undefined);
  if (!file.readable || initial === undefined) {
    return (
      <div className="meridian-skills-body">
        {heading}
        {!file.readable ? (
          <p>This file can’t be read as text.</p>
        ) : reply?.status === "refused" ? (
          <CatalogFailure words={reply.refusal.detail} retry={retry} />
        ) : (
          <LoadingNotice clock={clock} title="Loading…" />
        )}
      </div>
    );
  }
  const text = file.edit?.text ?? initial;
  const source = (
    <TextBox
      rows={14}
      className={
        isCode
          ? "meridian-form__input meridian-skills-text meridian-skills-code"
          : "meridian-form__input meridian-skills-text"
      }
      aria-label={path}
      value={text}
      readOnly={isReadOnly || isPartial}
      spellCheck={false}
      onChange={(event) => {
        // A restart releases the file read. Keep the same baseline even after undoing the edit.
        if (heldText === undefined) setHeldText(initial);
        onEdit(initial, event.currentTarget.value);
      }}
    />
  );
  if (isMarkdown && !isPartial) {
    return (
      <Activity mode={props.hasServiceAnswered ? "visible" : "hidden"}>
        <MarkdownField heading={heading} text={text} clock={clock} codeSpanReader={codeSpanReader}>
          {isReadOnly ? undefined : source}
        </MarkdownField>
      </Activity>
    );
  }
  return (
    <div className="meridian-skills-body">
      {heading}
      {isPartial && (
        <span className="meridian-skills-note">
          Read-only · Showing {formatCount(result.shownBytes)} of {formatCount(result.size)} bytes.
        </span>
      )}
      {source}
    </div>
  );
}
