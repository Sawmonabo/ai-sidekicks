import { useState } from "react";
import { useClipboardCopy } from "#renderer/services/platform/hooks/useClipboardCopy.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { TextBox } from "../TextBox/TextBox.js";
import { CopyButton } from "../CopyButton/CopyButton.js";

/** The original view can recover words without opening an editor on a different account. */
export function UnsentText({
  words,
}: {
  readonly words: readonly string[];
}): React.JSX.Element | null {
  const [open, setOpen] = useState(false);
  if (!words.length) return null;
  return (
    <details onToggle={(event) => setOpen(event.currentTarget.open)}>
      <summary className="meridian-clickable-word">Unsent text on this computer</summary>
      {open && <LocalCopy words={words} />}
    </details>
  );
}

function LocalCopy({ words }: { readonly words: readonly string[] }): React.JSX.Element {
  const [position, choose] = useState(0);
  const index = Math.min(position, words.length - 1);
  const text = words[index] ?? "";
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
      <TextBox
        className="meridian-form__input"
        rows={4}
        readOnly
        value={text}
        aria-label="Unsent text"
      />
      <CopyText key={index} text={text} />
    </>
  );
}

function CopyText({ text }: { readonly text: string }): React.JSX.Element {
  const copy = useClipboardCopy({ text });
  return <CopyButton label="Copy text" look="action" clipboardCopy={copy} />;
}
