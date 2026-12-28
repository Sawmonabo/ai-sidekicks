import { Fragment, useContext, useState, useSyncExternalStore } from "react";
import { BlockCopyRendererContext } from "../Markdown/block-copy-offer.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { TextBox } from "../TextBox/TextBox.js";

/** A local buffer that can outlive its editor. Discard only the version shown. */
export interface UnsentEdit {
  readonly label: string;
  readonly text: string;
  readonly discard?: () => void;
}

const NO_EDITS: readonly UnsentEdit[] = [];

/** The original view can recover words without opening an editor on a different account. */
export function UnsentText({
  words = [],
  edits,
}: {
  readonly words?: readonly string[];
  readonly edits?:
    | {
        readonly subscribe: (notify: () => void) => () => void;
        readonly snapshot: () => readonly UnsentEdit[];
      }
    | undefined;
}): React.JSX.Element | null {
  const [open, setOpen] = useState(false);
  const drafts = useSyncExternalStore(edits?.subscribe ?? idle, edits?.snapshot ?? empty);
  if (!words.length && !drafts.length) return null;
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="meridian-clickable-word">Unsent text on this computer</summary>
      {open && <LocalCopy words={[...words, ...drafts]} />}
    </details>
  );
}

function idle(): () => void {
  return () => undefined;
}

function empty(): readonly UnsentEdit[] {
  return NO_EDITS;
}

function LocalCopy({
  words,
}: {
  readonly words: readonly (string | UnsentEdit)[];
}): React.JSX.Element {
  const renderCopy = useContext(BlockCopyRendererContext);
  const [position, choose] = useState(0);
  const index = Math.min(position, words.length - 1);
  const selected = words[index] ?? "";
  const edit = typeof selected === "string" ? undefined : selected;
  const text = typeof selected === "string" ? selected : selected.text;
  return (
    <>
      {words.length > 1 && (
        <div className="meridian-dialog__actions">
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={!index}
            onClick={() => choose(index - 1)}
          >
            Previous
          </button>
          <span>
            {formatCount(index + 1)} of {formatCount(words.length)}
          </span>
          <button
            type="button"
            className="meridian-clickable-word"
            disabled={index + 1 === words.length}
            onClick={() => choose(index + 1)}
          >
            Next
          </button>
        </div>
      )}
      {edit && (
        <div>
          <bdi>{edit.label}</bdi>
        </div>
      )}
      <TextBox
        className="meridian-form__input"
        rows={4}
        readOnly
        value={text}
        aria-label="Unsent text"
      />
      <Fragment key={JSON.stringify([index, edit?.label])}>
        {renderCopy?.({ label: "Copy text", content: () => ({ text }) })}
      </Fragment>
      {edit?.discard && (
        <button type="button" className="meridian-clickable-word" onClick={edit.discard}>
          Discard draft
        </button>
      )}
    </>
  );
}
