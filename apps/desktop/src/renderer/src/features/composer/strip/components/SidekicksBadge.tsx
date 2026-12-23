import { useEffect, useState } from "react";
import type { ChildRunCounts } from "@ai-sidekicks/contracts/orchestration";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { GLYPH_SIZE_ROW } from "#renderer/styles/glyphs.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import {
  createChildRunLinks,
  readChildRunLinks,
} from "#renderer/services/daemon/child-run-links.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePushDrivenRead } from "#renderer/store/reads/hooks/usePushDrivenRead.js";
import { useSessionChildRunLinks } from "#renderer/store/session/hooks/useSessionChildRunLinks.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { readSidekicksBadge, visibleBadges } from "../badge.js";

/** What the badge reads, the session whose children it counts, and what its press opens. */
export interface SidekicksBadgeProps {
  readonly bridge: PlatformBridge;
  readonly sessionStore: SessionStore;
  /** Open the Sidekicks pane on its list. */
  readonly openSidekicks: () => void;
}

/** The badge, or `null` while the session dispatched nothing. */
export function SidekicksBadge(props: SidekicksBadgeProps): React.JSX.Element | null {
  const clock = useClock();
  const links = useSessionChildRunLinks(props.sessionStore, () =>
    createChildRunLinks(props.bridge, props.sessionStore, clock, readChildRunLinks),
  );
  const reading = usePushDrivenRead(links);
  const [last, setLast] = useState<{
    readonly owner: SessionStore;
    readonly counts: ChildRunCounts;
  }>();
  const owner = props.sessionStore;
  useEffect(() => {
    if (reading.kind === "loaded") setLast({ owner, counts: reading.value.counts });
  }, [owner, reading]);
  const badge = readSidekicksBadge(
    reading.kind === "loaded"
      ? reading.value.counts
      : last?.owner === owner
        ? last.counts
        : undefined,
  );
  const { isFocused } = useSessionViews();
  const { document } = useOwnerWindow();
  useEffect(() => {
    if (isFocused && badge.kind === "shown") {
      return visibleBadges.show(document, owner.sessionId);
    }
    return undefined;
  }, [badge.kind, document, isFocused, owner]);
  if (badge.kind === "hidden") {
    return null;
  }
  const waitingClass = badge.isWaiting ? " meridian-composer-strip__badge--waiting" : "";
  const count = formatCount(badge.count);
  return (
    <HoverLabel text={`Sidekicks ${count}`} textRole="name">
      <button
        type="button"
        className={`meridian-composer-strip__badge${waitingClass}`}
        onClick={props.openSidekicks}
      >
        <Glyph name="agent" size={GLYPH_SIZE_ROW} />
        <span
          className={badge.isCountDimmed ? "meridian-composer-strip__count--dimmed" : undefined}
        >
          {count}
        </span>
      </button>
    </HoverLabel>
  );
}
