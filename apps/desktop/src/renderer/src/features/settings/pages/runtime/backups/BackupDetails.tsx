import type { BackupListEntry } from "@ai-sidekicks/contracts/daemon/backup";

import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import {
  formatByteQuantity,
  formatDayClock,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";

/** The time shared by a backup's row and its confirmation. */
export function backupTime(
  backup: Pick<BackupListEntry, "takenAt">,
  now: number,
  locale: string,
): string {
  return formatDayClock(backup.takenAt, now, locale, "today at ");
}

/** A backup's time and size, and the version for a restore choice. */
export function BackupDetails(props: {
  readonly backup: Pick<BackupListEntry, "takenAt" | "totalBytes"> &
    Partial<Pick<BackupListEntry, "appVersion">>;
  readonly now: number;
  readonly locale: string;
  readonly showVersion?: boolean;
}): React.JSX.Element {
  const { backup, now, locale } = props;
  const size = formatByteQuantity(backup.totalBytes);
  return (
    <span>
      <WireFigure
        value={backupTime(backup, now, locale)}
        hoverLabel={formatZonedDateTime(backup.takenAt, locale)}
      />
      {" · "}
      <WireFigure value={size.text} hoverLabel={size.exactText} />
      {props.showVersion && backup.appVersion !== undefined ? (
        <>
          {" · version "}
          <WireFigure value={backup.appVersion} />
        </>
      ) : null}
    </span>
  );
}
