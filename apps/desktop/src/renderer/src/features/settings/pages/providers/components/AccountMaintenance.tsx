import type { ReactNode } from "react";
import { MACHINE_WAKE_HELPER_CLEANUP_FAILED_CODE } from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderWakeHelperState } from "@ai-sidekicks/contracts/provider/account/methods";
import { MachineSettingSwitchRow } from "#renderer/features/settings/components/MachineSettingSwitchRow.js";
import { useSettingsFileLoadingDelay } from "#renderer/features/settings/hooks/useSettingsFileLoadingDelay.js";
import type { MachineSettingsBinding } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { ACCOUNT_MAINTENANCE } from "../controls.js";

/** A parent suspends its children without overwriting their saved choices. */
export function AccountMaintenance({
  preferences,
  wakeHelper,
}: {
  readonly preferences: MachineSettingsBinding;
  readonly wakeHelper: ProviderWakeHelperState | undefined;
}): ReactNode {
  const bridge = usePlatformBridge();
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const { fresh, start, wake } = ACCOUNT_MAINTENANCE;
  const { keepAccountsFresh, startUsageWindowsAutomatically, wakeForWindowStart } =
    preferences.settings;
  const starting = keepAccountsFresh && startUsageWindowsAutomatically;
  const wakeLines = [
    starting
      ? wake.hint
      : `Turn on “${keepAccountsFresh ? start.label : fresh.label}” first to wake this computer when a window resets.`,
  ];
  const helper = bridge.app.wakeHelper;
  if (helper !== undefined) {
    wakeLines.push(helper.disclosure);
    if (
      starting &&
      wakeForWindowStart &&
      wakeHelper !== undefined &&
      wakeHelper.state !== "installed"
    ) {
      const remedy = helper[wakeHelper.state];
      if (remedy !== undefined) wakeLines.push(remedy);
    }
  }
  return (
    <section className="meridian-settings-provider-group">
      <MachineSettingSwitchRow
        preferences={preferences}
        member="keepAccountsFresh"
        control={fresh}
        descriptionLines={[
          fresh.hint,
          "For some token accounts, each check sends a short, billable message. Check now still works when this is off.",
        ]}
        isPastLoadingDelay={isPastLoadingDelay}
      />
      <div className="meridian-settings-provider-group__nested">
        <MachineSettingSwitchRow
          preferences={preferences}
          member="startUsageWindowsAutomatically"
          control={start}
          descriptionLines={[start.hint]}
          isPastLoadingDelay={isPastLoadingDelay}
          isSuspended={!keepAccountsFresh}
        />
        <div className="meridian-settings-provider-group__nested">
          <MachineSettingSwitchRow
            preferences={preferences}
            member="wakeForWindowStart"
            control={wake}
            descriptionLines={wakeLines}
            isPastLoadingDelay={isPastLoadingDelay}
            isSuspended={!starting}
            allowSuspendedRetry={
              preferences.refusalFor("wakeForWindowStart")?.code ===
              MACHINE_WAKE_HELPER_CLEANUP_FAILED_CODE
            }
          />
        </div>
      </div>
    </section>
  );
}
