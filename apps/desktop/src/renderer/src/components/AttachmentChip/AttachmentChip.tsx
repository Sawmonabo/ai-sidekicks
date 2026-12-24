import type { Clock } from "#renderer/lib/clock.js";
import { formatByteQuantity } from "#renderer/lib/wire/figures.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { Glyph } from "../Glyph/Glyph.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { LoadingNotice } from "../LoadingNotice/LoadingNotice.js";
import { WireFigure } from "../WireFigure/WireFigure.js";
import "./AttachmentChip.css";

/** A file or held review, removable in the box and read-only on a message. */
export function AttachmentChip(props: {
  readonly name: string;
  readonly open?: (() => void) | undefined;
  readonly review?: boolean;
  readonly markCount?: number | undefined;
  readonly sizeBytes: number | undefined;
  readonly copying?: Clock | undefined;
  readonly remove?: (() => void) | undefined;
}): React.JSX.Element {
  const size =
    props.markCount !== undefined || props.sizeBytes === undefined
      ? undefined
      : formatByteQuantity(props.sizeBytes);
  const content = (
    <>
      <Glyph
        name={props.review ? "diff" : props.markCount !== undefined ? "comment" : "artifact"}
        size={GLYPH_SIZE_ROW}
      />
      {props.review ? props.name : <WireFigure value={props.name} truncate />}
      {size === undefined ? null : props.copying === undefined ? (
        <HoverLabel
          text={size.exactText === size.text ? undefined : size.exactText}
          textRole="description"
        >
          <span className="meridian-attachment-chip__size">{size.text}</span>
        </HoverLabel>
      ) : (
        <LoadingNotice title="Copying…" placement="inline" clock={props.copying} />
      )}
    </>
  );
  return (
    <span className="meridian-attachment-chip" data-review={props.review}>
      {props.open === undefined ? (
        content
      ) : (
        <button type="button" className="meridian-attachment-chip__open" onClick={props.open}>
          {content}
        </button>
      )}
      {props.remove === undefined ? null : (
        <HoverLabel text={`Remove ${props.name}`} textRole="name">
          <button type="button" className="meridian-attachment-chip__remove" onClick={props.remove}>
            <Glyph name="close" size={GLYPH_SIZE_ROW} />
          </button>
        </HoverLabel>
      )}
    </span>
  );
}
