import { Menu } from "@base-ui/react/menu";
import { useState, useSyncExternalStore } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { OverlayMenuPopup } from "#renderer/components/OverlayPopups/OverlayMenuPopup.js";
import { commandContributionRegistry } from "#renderer/registries/commands/contributions.js";
import { commandRegistry } from "#renderer/registries/commands/registry.js";
import { CLOUD_SEND_COMMAND_ID } from "#renderer/registries/composer/registry.js";
import "./SessionMenu.css";

/** Session actions are contributed while their owner can serve them, just as in the palette. */
export function SessionMenu(): React.JSX.Element | null {
  const cloud = useSyncExternalStore(subscribe, () => commandRegistry.get(CLOUD_SEND_COMMAND_ID));
  const [showReason, setShowReason] = useState(false);
  if (cloud === undefined) {
    return null;
  }
  const reason = cloud.isUnavailable ? cloud.description : undefined;
  return (
    <Menu.Root onOpenChange={() => setShowReason(false)}>
      <Menu.Trigger aria-label="Session menu" className="meridian-disclosure-trigger">
        <Glyph name="more" />
      </Menu.Trigger>
      <OverlayMenuPopup className="meridian-session-menu">
        <HoverLabel text={reason} textRole="description">
          <Menu.Item
            className="meridian-session-menu__row"
            aria-disabled={reason !== undefined}
            closeOnClick={reason === undefined}
            onClick={() => {
              if (reason !== undefined) {
                setShowReason(true);
              } else {
                commandRegistry.recordInvocation(cloud.id);
                void cloud.run();
              }
            }}
          >
            {cloud.title}
          </Menu.Item>
        </HoverLabel>
        {showReason && reason !== undefined ? (
          <AnnouncedLine element="div" words={reason} politeness="polite" />
        ) : null}
      </OverlayMenuPopup>
    </Menu.Root>
  );
}

function subscribe(listener: () => void): () => void {
  return commandContributionRegistry.subscribe(listener);
}
