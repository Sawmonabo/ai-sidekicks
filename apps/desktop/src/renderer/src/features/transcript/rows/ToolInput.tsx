import { useState } from "react";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { byteFigurePart } from "#renderer/lib/figure-sentence.js";
import type { PublishedText } from "#renderer/lib/text/published.js";
import { FullBody } from "./bodies/FullBody.js";
import "./ToolInput.css";

/** Reveal a tool's complete input on demand. A large input belongs to the opening event. */
export function ToolInput({
  name,
  input,
}: {
  readonly name: string;
  readonly input:
    | PublishedText
    | string
    | { readonly rowId: string; readonly contentLength: number };
}): React.JSX.Element {
  const [open, setOpen] = useState(false);
  const large = typeof input !== "string" && "rowId" in input;
  return (
    <details
      className="meridian-tool-card__arguments"
      onToggle={(event) => setOpen(event.currentTarget.open)}
    >
      <summary data-copy-excluded="" title={name}>
        {large ? (
          <FigureSentence parts={["Input (", byteFigurePart("wire", input.contentLength), ")"]} />
        ) : (
          "Input"
        )}
      </summary>
      {!open ? null : large ? (
        <FullBody rowId={input.rowId} name="input">
          {(text) => <pre>{text}</pre>}
        </FullBody>
      ) : (
        <pre>{input.slice(0)}</pre>
      )}
    </details>
  );
}
