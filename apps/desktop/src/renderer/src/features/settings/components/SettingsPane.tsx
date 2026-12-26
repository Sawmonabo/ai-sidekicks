import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { SettingsPageContent } from "./SettingsPageContent.js";
import type { SettingsPageRegistry } from "../pages/registry.js";
import type { SettingsPageContext } from "../types.js";
import type { SettingsPageId } from "#renderer/routing/settings-page-ids.js";

/** Props for {@link SettingsPane}. */
export interface SettingsPaneProps {
  readonly pageId: SettingsPageId | undefined;
  /** The address's own page part, so an unknown one can be named back. */
  readonly attempted: string;
  readonly context: SettingsPageContext;
  readonly pages: SettingsPageRegistry;
  /** Only a search result moves focus to the heading before landing. */
  readonly isSearchHit: boolean;
  /** Whether the open page draws its body; until the service answers, heading and note alone. */
  readonly isPageBodyDrawn: boolean;
}

/** The open page or the unknown address. */
export function SettingsPane(props: SettingsPaneProps): React.JSX.Element {
  if (props.pageId !== undefined) {
    return (
      <SettingsPageContent
        pageId={props.pageId}
        context={props.context}
        pages={props.pages}
        isSearchHit={props.isSearchHit}
        isBodyDrawn={props.isPageBodyDrawn}
      />
    );
  }
  return (
    <Nothing kind="error" placement="block" title={`No settings page named “${props.attempted}”`} />
  );
}
