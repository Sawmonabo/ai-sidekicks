import "./Body.css";

import { MACHINE_SETTINGS_DEFAULTS } from "@ai-sidekicks/contracts/machine/settings";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { MachineSettingRow } from "../../components/MachineSettingRow.js";
import { PreferenceToggleRow } from "../../components/PreferenceToggleRow.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "../../types.js";
import { MOMENT_KINDS, NOTIFICATION_CONTROLS } from "./controls.js";
import { NotificationPermissionNotice } from "./components/NotificationPermissionNotice.js";
import { DeliverySettings } from "./components/DeliverySettings.js";

/** This machine's icon and banner settings, followed by the two independent delivery channels. */
export function Body({ bridge }: SettingsPageContext): React.JSX.Element {
  const preferences = useMachineSettings(bridge);
  const clock = useClock();
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  const settings = preferences.settings.notifications;
  const defaults = MACHINE_SETTINGS_DEFAULTS.notifications;
  const isPending = preferences.isPending("notifications");
  return (
    <div className="meridian-settings-page">
      <section
        className="meridian-settings-page__block"
        aria-label={NOTIFICATION_CONTROLS.appIconCount.heading}
      >
        <MachineSettingRow
          preferences={preferences}
          member="notifications"
          control={NOTIFICATION_CONTROLS.appIconCount}
          descriptionLines={[]}
          isPastLoadingDelay={isPastLoadingDelay}
          renderControlRow={() => (
            <>
              <PreferenceToggleRow
                control={NOTIFICATION_CONTROLS.appIconCount}
                checked={settings.appIconCount}
                checkedByDefault={defaults.appIconCount}
                isPending={isPending}
                onCheckedChange={(appIconCount) => {
                  preferences.choose("notifications", { ...settings, appIconCount });
                }}
              />
              <PreferenceToggleRow
                control={NOTIFICATION_CONTROLS.notifyOutsideApp}
                descriptionLines={[NOTIFICATION_CONTROLS.notifyOutsideApp.hint]}
                checked={settings.notifyOutsideApp}
                checkedByDefault={defaults.notifyOutsideApp}
                isPending={isPending}
                onCheckedChange={(notifyOutsideApp) => {
                  preferences.choose("notifications", { ...settings, notifyOutsideApp });
                }}
              />
              <div className="meridian-notification-kinds">
                {MOMENT_KINDS.map((kind) => (
                  <PreferenceToggleRow
                    key={kind}
                    control={NOTIFICATION_CONTROLS[kind]}
                    descriptionLines={[
                      settings.notifyOutsideApp
                        ? NOTIFICATION_CONTROLS[kind].hint
                        : "Turned off above.",
                    ]}
                    checked={settings.kinds[kind]}
                    checkedByDefault={defaults.kinds[kind]}
                    isPending={isPending || !settings.notifyOutsideApp}
                    onCheckedChange={(checked) => {
                      preferences.choose("notifications", {
                        ...settings,
                        kinds: { ...settings.kinds, [kind]: checked },
                      });
                    }}
                  />
                ))}
              </div>
              <p className="meridian-settings-page__aside">
                A session muted from its menu stays quiet about finishing and failing, and still
                tells you when it is waiting on you.
              </p>
            </>
          )}
        />
        <NotificationPermissionNotice bridge={bridge} />
      </section>
      {preferences.snapshot.reading !== undefined && (
        <DeliverySettings bridge={bridge} preferences={preferences} />
      )}
    </div>
  );
}
