import { useState } from "react";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useInlineConfirm } from "#renderer/hooks/useInlineConfirm.js";
import { SKILL_ENTRY_PATH } from "#renderer/lib/skill-entry.js";
import { formatByteQuantity } from "#renderer/lib/wire/figures.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { fileCount } from "../folder.js";
import { changeFiles, type FileQuestion, type FolderDraft } from "./draft.js";

/** The ordered folder and its inline questions. Only Save commits the edits made here. */
export function FilesPanel(props: {
  readonly draft: FolderDraft;
  readonly openPath: string;
  readonly refusal: { readonly path: string; readonly reason: string } | undefined;
  readonly question: FileQuestion | undefined;
  readonly onOpen: (path: string) => void;
  readonly onAsk: (question: FileQuestion | undefined) => void;
  readonly onChange: (draft: FolderDraft, path: string) => void;
}): React.JSX.Element {
  const { draft, openPath, onAsk, question, onChange } = props;
  const canEdit = draft.base?.origin !== "plugin";
  const prompt = question !== undefined && (
    <FilePrompt
      key={question.kind === "add" ? "add" : question.kind + question.path}
      draft={draft}
      question={question}
      onCancel={() => onAsk(undefined)}
      onChange={onChange}
    />
  );
  return (
    <div className="meridian-skills-files">
      <div className="meridian-skills-inline">
        <strong>Files</strong>
        <span className="meridian-skills-note">{fileCount(draft.files.length)}</span>
        {canEdit && (
          <button
            type="button"
            disabled={question !== undefined}
            className="meridian-link-button"
            onClick={() => onAsk({ kind: "add" })}
          >
            Add file
          </button>
        )}
      </div>
      {question?.kind === "add" && prompt}
      <ul>
        {draft.files.map(({ path, readable, size }) => (
          <li key={path} data-current={openPath === path}>
            {question !== undefined && question.kind !== "add" && question.path === path ? (
              prompt
            ) : (
              <>
                <button
                  type="button"
                  aria-current={openPath === path ? "true" : undefined}
                  className="meridian-skills-file"
                  onClick={() => props.onOpen(path)}
                >
                  <code>{path}</code>
                  {!readable && <span> · {formatByteQuantity(size).text}</span>}
                </button>
                {path === SKILL_ENTRY_PATH ? (
                  <span className="meridian-skills-note">the skill</span>
                ) : (
                  canEdit && (
                    <div className="meridian-skills-file-actions">
                      <HoverLabel textRole="name" text={`Rename ${path}`}>
                        <button
                          type="button"
                          disabled={question !== undefined}
                          className="meridian-clickable-word"
                          onClick={() => onAsk({ kind: "rename", path })}
                        >
                          <Glyph name="pencil" />
                        </button>
                      </HoverLabel>
                      <HoverLabel textRole="name" text={`Delete ${path}`}>
                        <button
                          type="button"
                          disabled={question !== undefined}
                          className="meridian-clickable-word"
                          onClick={() => onAsk({ kind: "delete", path })}
                        >
                          <Glyph name="close" />
                        </button>
                      </HoverLabel>
                    </div>
                  )
                )}
              </>
            )}
            {props.refusal?.path === path && <CatalogFailure words={props.refusal.reason} />}
          </li>
        ))}
      </ul>
      <span className="meridian-skills-note">
        Every file travels with this skill. Relative paths can include folders.
      </span>
    </div>
  );
}

function FilePrompt({
  draft,
  question,
  onCancel,
  onChange,
}: {
  readonly draft: FolderDraft;
  readonly question: FileQuestion;
  readonly onCancel: () => void;
  readonly onChange: (draft: FolderDraft, path: string) => void;
}): React.JSX.Element {
  const [typed, setTyped] = useState(question.kind === "add" ? "" : question.path);
  const [error, setError] = useState<string>();
  const isDeleting = question.kind === "delete";
  function apply(): void {
    const result = changeFiles(draft, question, typed);
    if ("error" in result) setError(result.error);
    else onChange(result.draft, result.openPath);
  }
  if (isDeleting) return <DeleteFile path={question.path} onCancel={onCancel} onDelete={apply} />;
  return (
    <form
      className="meridian-skills-prompt"
      onSubmit={(event) => {
        event.preventDefault();
        apply();
      }}
    >
      <input
        className="meridian-form__input meridian-form__input--wire"
        type="text"
        ref={focusPath}
        aria-label="File path"
        placeholder="references/style.md"
        value={typed}
        onChange={(event) => {
          setTyped(event.currentTarget.value);
          setError(undefined);
        }}
      />
      {error && <CatalogFailure words={error} />}
      <div className="meridian-skills-inline">
        <button
          type="submit"
          className="meridian-action-button meridian-action-button--compact meridian-action-button--raised"
        >
          {question.kind === "add" ? "Add file" : "Rename"}
        </button>
        <button type="button" className="meridian-clickable-word" onClick={onCancel}>
          Cancel
        </button>
      </div>
    </form>
  );
}

function focusPath(input: HTMLInputElement | null): void {
  input?.select();
}

function DeleteFile(props: {
  readonly path: string;
  readonly onDelete: () => void;
  readonly onCancel: () => void;
}): React.JSX.Element {
  const confirm = useInlineConfirm(props.onCancel);
  return (
    <div {...confirm} className="meridian-skills-prompt">
      <span>
        Delete <code>{props.path}</code>?
      </span>
      <div className="meridian-skills-inline">
        <button
          type="button"
          className="meridian-action-button meridian-action-button--compact meridian-action-button--destructive"
          onClick={props.onDelete}
        >
          Delete
        </button>
        <button type="button" className="meridian-clickable-word" onClick={props.onCancel}>
          Keep it
        </button>
      </div>
    </div>
  );
}
