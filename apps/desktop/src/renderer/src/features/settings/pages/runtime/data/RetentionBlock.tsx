import type { ReactNode } from "react";
import {
  DEFAULT_KEEP_DIAGNOSTIC_LOGS_DAYS,
  DEFAULT_KEEP_SESSIONS_DAYS,
} from "@ai-sidekicks/contracts/daemon/retention";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { MachineSettingsReadFailure } from "#renderer/features/settings/components/MachineSettingRow.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { RUNTIME_CONTROLS } from "../controls.js";
import { DeleteConfirm } from "#renderer/features/settings/components/DeleteConfirm.js";
import { RetentionPeriod } from "./RetentionPeriod.js";
import { useRetention } from "./hooks/useRetention.js";

/** The retention periods and the separate, explicit deletion of eligible sessions. */
export function RetentionBlock({ children }: { readonly children?: ReactNode }): ReactNode {
  const preferences = useMachineSettings(usePlatformBridge());
  const retention = useRetention();
  const { bounds, pending, feedFailure, saveFailure, failure, preview, receipt } = retention;
  const disabled = pending !== undefined || feedFailure !== undefined;
  const { reading, readRefusal } = preferences.snapshot;
  const canPreview =
    !disabled &&
    reading !== undefined &&
    readRefusal === undefined &&
    !preferences.isPending("backup") &&
    bounds !== undefined;
  return (
    <>
      <section className="meridian-settings-page__block">
        <h3 className="meridian-settings-page__section-head">What it keeps</h3>
        <RetentionPeriod
          control={RUNTIME_CONTROLS.keepDiagnosticLogsFor}
          days={bounds?.keepDiagnosticLogsDays}
          defaultDays={DEFAULT_KEEP_DIAGNOSTIC_LOGS_DAYS}
          periods={[DEFAULT_KEEP_DIAGNOSTIC_LOGS_DAYS, 14, 30, 60, 90]}
          disabled={disabled}
          onChange={(keepDiagnosticLogsDays) => void retention.save({ keepDiagnosticLogsDays })}
        />
        <RetentionPeriod
          control={RUNTIME_CONTROLS.keepSessionsFor}
          days={bounds?.keepSessionsDays}
          defaultDays={DEFAULT_KEEP_SESSIONS_DAYS}
          description={
            "After this, a finished session can be deleted. " +
            "Nothing goes until Delete old data is pressed."
          }
          periods={[30, 60, DEFAULT_KEEP_SESSIONS_DAYS, 180, 365]}
          disabled={disabled}
          onChange={(keepSessionsDays) => void retention.save({ keepSessionsDays })}
        />
        {saveFailure && (
          <InlineRefusal
            {...saveFailure.refusal}
            onTryAgain={disabled ? undefined : () => void retention.save(saveFailure.change)}
          />
        )}
        {feedFailure && (
          <InlineRefusal
            isQuiet
            code={feedFailure.code}
            detail="Retention updates paused"
            onTryAgain={retention.retry}
          />
        )}
      </section>
      {children}
      <section className="meridian-settings-page__block">
        <PreferenceRow
          control={RUNTIME_CONTROLS.deleteOldData}
          controlElementId={undefined}
          changedFromDefault={undefined}
          descriptionLines={[
            "Removes sessions and their logs past their retention, while Erase all data removes everything the service holds.",
          ]}
          renderControl={(description) => (
            <button
              type="button"
              aria-describedby={description}
              className="meridian-settings-page__action meridian-action-button"
              disabled={!canPreview || preview !== undefined}
              onClick={() => void retention.ask()}
            >
              {pending === "preview"
                ? "Checking…"
                : pending === "purge"
                  ? "Deleting…"
                  : "Delete old data"}
            </button>
          )}
        />
        {preview && canPreview && (
          <DeleteConfirm
            verb="Delete"
            words={confirmWords(preview.archivedSessionCount)}
            onConfirm={() => void retention.purge()}
            onCancel={retention.cancel}
          />
        )}
        {receipt && <AnnouncedLine element="p" words={receipt} politeness="polite" />}
        {failure && <InlineRefusal {...failure} />}
        <MachineSettingsReadFailure preferences={preferences} />
      </section>
    </>
  );
}

function confirmWords(count: number): string {
  const sessions = count === 1 ? "session and its logs" : "sessions and their logs";
  return (
    `Delete ${formatCount(count)} archived ${sessions}? ` +
    "Each chat's session workspace goes too. Files in project folders stay. This cannot be undone. " +
    "The next backup removes deleted sessions from the mirror. Earlier database copies can keep them for up to four weeks, longer if backups stop."
  );
}
