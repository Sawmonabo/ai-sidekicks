import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import type { SessionDisplayTitle } from "#renderer/store/session/directory/display-title.js";

/** The session title, faint and italic only while the session has no name or first message. */
export function SessionTitle({
  title,
}: {
  readonly title: SessionDisplayTitle;
}): React.JSX.Element {
  return (
    <HoverLabel text={title.text} textRole="visible-text">
      <span className="meridian-session-header__session-title" data-untitled={title.isUntitled}>
        {title.isUntitled ? title.text : <WireFigure value={title.text} />}
      </span>
    </HoverLabel>
  );
}
