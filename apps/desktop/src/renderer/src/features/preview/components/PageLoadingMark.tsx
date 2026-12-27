import "./PageLoadingMark.css";

import { Glyph } from "#renderer/components/Glyph/Glyph.js";

/** The active page's loading mark moves to Reload when the strip disappears. */
export function PageLoadingMark(): React.JSX.Element {
  return (
    <span className="meridian-preview-loading" aria-hidden="true">
      <span className="meridian-preview-loading__turn">
        <Glyph name="reload" />
      </span>
    </span>
  );
}
