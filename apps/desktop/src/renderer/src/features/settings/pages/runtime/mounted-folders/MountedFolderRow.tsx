import { placedPath } from "#renderer/lib/place.js";
import type { RepoMountReadResponse } from "@ai-sidekicks/contracts/repo/folders";
import type { ReactNode } from "react";
import { Chip } from "#renderer/components/Chip/Chip.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { mountHealthReading, mountLifecycleReading } from "#renderer/store/mount-axis-readings.js";
import { formatDateTime, formatZonedDateTime } from "#renderer/lib/wire/figures.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";

/** One row: the path, the two axes, and when the mount was last probed. */
export function MountedFolderRow(props: { readonly mount: RepoMountReadResponse }): ReactNode {
  const clockLocale = useClockLocale();
  const { mount } = props;
  const lifecycle = mountLifecycleReading(mount.state);
  const health = mountHealthReading(mount);
  return (
    <div className="meridian-mount-list__row">
      <span className="meridian-mount-list__path">
        <WireFigure value={placedPath(mount.localPath, mount.place)} />
      </span>
      <span className="meridian-mount-list__root">
        <WireFigure value={placedPath(mount.canonicalRoot, mount.place)} />
      </span>
      <span className="meridian-mount-list__axes">
        <Chip tone={lifecycle.tone} label={`Attachment: ${lifecycle.label}`} glyph="dot" />
        <Chip tone={health.tone} label={`Health: ${health.label}`} glyph="clock" />
        <Chip tone="neutral" label={mount.vcsType === "none" ? "Plain folder" : "Git"} />
      </span>
      <span className="meridian-mount-list__probe">
        Last probed at{" "}
        <WireFigure
          value={formatDateTime(mount.health.checkedAt, clockLocale)}
          hoverLabel={formatZonedDateTime(mount.health.checkedAt, clockLocale)}
        />
      </span>
    </div>
  );
}
