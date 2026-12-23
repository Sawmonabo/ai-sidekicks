import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { GLYPH_SIZE_CHROME } from "#renderer/styles/glyphs.js";
import { SettingsPageContent } from "./SettingsPageContent.js";
import type { SettingsPageRegistry } from "../pages/registry.js";
import type { SettingsPageContext } from "../types.js";
import type { SettingsPageId } from "#renderer/routing/settings-page-ids.js";
import type { PendingSearchHit } from "../pending-search-hit.js";

/** Props for {@link SettingsPane}. */
export interface SettingsPaneProps {
  readonly pageId: SettingsPageId | undefined;
  /** The address's own page part, so an unknown one can be named back. */
  readonly attempted: string;
  readonly context: SettingsPageContext;
  readonly pages: SettingsPageRegistry;
  /** Moves on every search hit, including a second hit on what is already open. */
  readonly hitOrdinal: number;
  /** The search hit waiting for the page it opened, which that page takes once. */
  readonly pendingSearchHit: PendingSearchHit;
  /** Whether the open page draws its body; until the service answers, heading and note alone. */
  readonly isPageBodyDrawn: boolean;
  /** Returns to the page list; present only while the window shows one pane at a time. */
  readonly onShowPageList: (() => void) | undefined;
}

/** The open page or the unknown address, with a way back to the list on narrow windows. */
export function SettingsPane(props: SettingsPaneProps): React.JSX.Element {
  const { onShowPageList } = props;
  return (
    <>
      {onShowPageList === undefined ? null : (
        <button
          type="button"
          className="meridian-settings__back"
          // The rail's own button is named Settings; this one steps back to the page list.
          aria-label="Back to the Settings pages"
          onClick={onShowPageList}
        >
          <Glyph name="chevron-left" size={GLYPH_SIZE_CHROME} /> Settings
        </button>
      )}
      {renderPaneBody(props)}
    </>
  );
}

function renderPaneBody(props: SettingsPaneProps): React.JSX.Element {
  if (props.pageId !== undefined) {
    return (
      <SettingsPageContent
        pageId={props.pageId}
        context={props.context}
        pages={props.pages}
        hitOrdinal={props.hitOrdinal}
        pendingSearchHit={props.pendingSearchHit}
        isBodyDrawn={props.isPageBodyDrawn}
      />
    );
  }
  return (
    <Nothing
      kind="error"
      placement="block"
      title="That settings address does not name a page"
      detail={`Nothing in settings is called “${props.attempted}”. The page list names every page.`}
    />
  );
}
