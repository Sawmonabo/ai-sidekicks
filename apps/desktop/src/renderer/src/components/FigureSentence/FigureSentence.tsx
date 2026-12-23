// A sentence that carries figures in its words, drawn inline with each figure in the class its
// origin calls for.

import { DerivedFigure } from "../DerivedFigure/DerivedFigure.js";
import { WireFigure } from "../WireFigure/WireFigure.js";
import type { FigureSentencePart } from "#renderer/lib/figure-sentence.js";

/** A sentence drawn inline, with each figure in its own figure class. */
export function FigureSentence(props: {
  readonly parts: readonly FigureSentencePart[];
}): React.JSX.Element | null {
  if (props.parts.length === 0) return null;
  // Keep the words and figures in a single text flow inside flex and grid layouts.
  return (
    <span>
      {props.parts.map((part, index) =>
        typeof part === "string" ? (
          part
        ) : "wire" in part ? (
          <WireFigure key={index} value={part.wire} hoverLabel={part.hoverLabel} />
        ) : (
          <DerivedFigure key={index} text={part.derived} hoverLabel={part.hoverLabel} />
        ),
      )}
    </span>
  );
}
