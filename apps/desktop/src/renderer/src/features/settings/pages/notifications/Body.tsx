import "./Body.css";

import {
  MACHINE_SETTINGS_DEFAULTS,
  NOTIFICATION_KINDS,
} from "@ai-sidekicks/contracts/machine/settings";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { NotificationRow } from "./components/NotificationRow.js";
import { PreferenceToggleRow } from "../../components/PreferenceToggleRow.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "../../types.js";
import { NOTIFICATION_CONTROLS } from "./controls.js";
import { NotificationPermissionNotice } from "./components/NotificationPermissionNotice.js";
import { DeliverySettings } from "./components/DeliverySettings.js";

/** This machine's icon and banner settings, followed by the two independent delivery channels. */
export function Body({ bridge }: SettingsPageContext): React.JSX.Element {
  const preferences = useMachineSettings(bridge);
  const clock = useClock();
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  const file = { preferences, isPastLoadingDelay };
  const settings = preferences.settings.notifications;
  const defaults = MACHINE_SETTINGS_DEFAULTS.notifications;
  const isPending = preferences.isPending("notifications");
  return (
    <div className="meridian-settings-page">
      <section
        className="meridian-settings-page__block"
        aria-label={NOTIFICATION_CONTROLS.appIconCount.heading}
      >
        {(["appIconCount", "notifyOutsideApp"] as const).map((field) => {
          const control = NOTIFICATION_CONTROLS[field];
          return (
            <NotificationRow key={field} file={file} control={control} field={field}>
              <PreferenceToggleRow
                control={control}
                descriptionLines={control.hint ? [control.hint] : []}
                checked={settings[field]}
                checkedByDefault={defaults[field]}
                isPending={isPending}
                onCheckedChange={(value) => preferences.choose("notifications", { field, value })}
              />
            </NotificationRow>
          );
        })}
        <div className="meridian-notification-kinds">
          {NOTIFICATION_KINDS.map((kind) => (
            <NotificationRow
              key={kind}
              file={file}
              control={NOTIFICATION_CONTROLS[kind]}
              field="banner"
              kind={kind}
            >
              <PreferenceToggleRow
                control={NOTIFICATION_CONTROLS[kind]}
                descriptionLines={[
                  settings.notifyOutsideApp
                    ? NOTIFICATION_CONTROLS[kind].hint
                    : "Turned off above.",
                ]}
                checked={settings.kinds[kind]}
                checkedByDefault={defaults.kinds[kind]}
                isPending={isPending || !settings.notifyOutsideApp}
                onCheckedChange={(value) =>
                  preferences.choose("notifications", { field: "banner", kind, value })
                }
              />
            </NotificationRow>
          ))}
        </div>
        <p className="meridian-settings-page__aside">
          A session muted from its menu stays quiet about finishing and failing, and still tells you
          when it is waiting on you.
        </p>
        <NotificationPermissionNotice bridge={bridge} />
      </section>
      <DeliverySettings bridge={bridge} file={file} />
    </div>
  );
}
