import type { Clock } from "#renderer/lib/clock.js";
import { formatByteQuantity } from "#renderer/lib/wire/figures.js";
import { Glyph } from "../Glyph/Glyph.js";
import { LoadingNotice } from "../LoadingNotice/LoadingNotice.js";
import { WireFigure } from "../WireFigure/WireFigure.js";
import "./AttachmentChip.css";

/** A picked or staged file, removable in the box and read-only on a message. */
export function AttachmentChip(props: {
  readonly name: string;
  readonly markCount?: number | undefined;
  readonly sizeBytes: number | undefined;
  readonly copying?: Clock | undefined;
  readonly remove?: (() => void) | undefined;
}): React.JSX.Element {
  const size =
    props.markCount !== undefined || props.sizeBytes === undefined
      ? undefined
      : formatByteQuantity(props.sizeBytes);
  return (
    <span className="meridian-attachment-chip">
      <Glyph name={props.markCount === undefined ? "artifact" : "comment"} />
      <WireFigure value={props.name} />
      {size === undefined ? null : props.copying === undefined ? (
        <WireFigure value={size.text} hoverLabel={size.exactText} />
      ) : (
        <LoadingNotice title="Copying…" placement="inline" clock={props.copying} />
      )}
      {props.remove === undefined ? null : (
        <button
          type="button"
          className="meridian-attachment-chip__remove"
          aria-label={`Remove ${props.name}`}
          onClick={props.remove}
        >
          <Glyph name="close" />
        </button>
      )}
    </span>
  );
}
