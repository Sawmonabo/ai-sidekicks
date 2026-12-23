import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { joinFigureSentence } from "#renderer/lib/figure-sentence.js";
import { formatCompactCount } from "#renderer/lib/wire/figures.js";
import { itemCountWords } from "../words.js";

/** Compact on the canvas, with the complete item count on hover. */
export function ItemCount({ count }: { readonly count: number }): React.JSX.Element {
  return (
    <WireFigure
      value={formatCompactCount(count)}
      hoverLabel={joinFigureSentence(itemCountWords(count, "wire"))}
    />
  );
}
