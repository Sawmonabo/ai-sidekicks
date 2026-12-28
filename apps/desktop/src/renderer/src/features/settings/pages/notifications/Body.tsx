import "./Body.css";

import { Fragment, useSyncExternalStore, type ReactNode } from "react";
import {
  MACHINE_SETTINGS_DEFAULTS,
  NOTIFICATION_KINDS,
} from "@ai-sidekicks/contracts/machine/settings";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type {
  BrowserNotificationSettings,
  DeviceSwitch,
} from "#renderer/services/web/notifications/preferences.js";
import type { NotificationSwitches } from "#renderer/store/persistence/web-notifications.js";
import { NotificationRow } from "./components/NotificationRow.js";
import { PreferenceToggleRow } from "../../components/PreferenceToggleRow.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "../../types.js";
import { DEVICE_HEADING, NOTIFICATION_CONTROLS } from "./controls.js";
import { NotificationPermissionNotice } from "./components/NotificationPermissionNotice.js";
import { DeliverySettings } from "./components/DeliverySettings.js";

/** The two delivery addresses are available only where the machine stores them. */
export function Body({ bridge }: SettingsPageContext): React.JSX.Element {
  return (
    <div className="meridian-settings-page">
      {bridge.webNotifications ? (
        <BrowserSettings notifications={bridge.webNotifications} />
      ) : (
        <ComputerSettings bridge={bridge} />
      )}
    </div>
  );
}

function ComputerSettings({ bridge }: Pick<SettingsPageContext, "bridge">): React.JSX.Element {
  const preferences = useMachineSettings(bridge);
  const clock = useClock();
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, clock);
  const file = { preferences, isPastLoadingDelay };
  return (
    <>
      <section
        className="meridian-settings-page__block"
        aria-label={NOTIFICATION_CONTROLS.appIconCount.heading}
      >
        <Switches
          settings={preferences.settings.notifications}
          pending={preferences.isPending("notifications")}
          choose={(field, value) =>
            preferences.choose(
              "notifications",
              field === "appIconCount" || field === "notifyOutsideApp"
                ? { field, value }
                : { field: "banner", kind: field, value },
            )
          }
          row={(field, control) => (
            <NotificationRow
              key={field}
              file={file}
              control={NOTIFICATION_CONTROLS[field]}
              {...(field === "appIconCount" || field === "notifyOutsideApp"
                ? { field }
                : { field: "banner" as const, kind: field })}
            >
              {control}
            </NotificationRow>
          )}
        />
        <NotificationPermissionNotice bridge={bridge} />
      </section>
      <DeliverySettings bridge={bridge} file={file} />
    </>
  );
}

function BrowserSettings({
  notifications,
}: {
  readonly notifications: BrowserNotificationSettings;
}): React.JSX.Element {
  const clock = useClock();
  const { settings, pending, permission, refused, failure } = useSyncExternalStore(
    notifications.subscribe,
    notifications.snapshot,
  );
  return (
    <section className="meridian-settings-page__block" aria-label={DEVICE_HEADING}>
      {settings ? (
        <Switches
          settings={settings}
          pending={pending}
          choose={(field, value) => notifications.choose(field, value)}
          row={(field, control) => (
            <Fragment key={field}>
              {control}
              {field === refused && (
                <InlineRefusal
                  code="notifications.save"
                  detail="Couldn't save this setting · Check browser storage"
                  onTryAgain={() => notifications.retry()}
                />
              )}
            </Fragment>
          )}
        />
      ) : (
        !failure && <LoadingNotice title="Loading…" clock={clock} />
      )}
      {settings?.notifyOutsideApp && permission === "not-determined" && (
        <div>
          <button
            type="button"
            className="meridian-settings-page__action meridian-action-button"
            disabled={pending}
            onClick={() => notifications.requestPermission()}
          >
            Allow notifications
          </button>
        </div>
      )}
      {settings?.notifyOutsideApp && (permission === "denied" || permission === "unsupported") && (
        <AnnouncedLine
          element="p"
          className="meridian-settings-page__aside"
          words={
            permission === "denied"
              ? "Notifications blocked · Allow in browser settings"
              : "This browser cannot show notifications outside the app."
          }
          politeness="polite"
        />
      )}
      {failure && !refused && (
        <InlineRefusal
          isQuiet
          code="notifications.setup"
          detail={failure}
          onTryAgain={() => notifications.retry()}
        />
      )}
    </section>
  );
}

function Switches({
  settings,
  pending,
  choose,
  row,
}: {
  readonly settings: NotificationSwitches;
  readonly pending: boolean;
  readonly choose: (field: DeviceSwitch, value: boolean) => void;
  readonly row: (field: DeviceSwitch, control: ReactNode) => ReactNode;
}): React.JSX.Element {
  const defaults = MACHINE_SETTINGS_DEFAULTS.notifications;
  function toggle(field: DeviceSwitch): ReactNode {
    const control = NOTIFICATION_CONTROLS[field];
    const master = field === "appIconCount" || field === "notifyOutsideApp";
    const off = !master && !settings.notifyOutsideApp;
    const hint = off ? "Turned off above." : control.hint;
    return row(
      field,
      <PreferenceToggleRow
        control={control}
        descriptionLines={hint ? [hint] : []}
        checked={master ? settings[field] : settings.kinds[field]}
        checkedByDefault={master ? defaults[field] : defaults.kinds[field]}
        isPending={pending || off}
        onCheckedChange={(value) => choose(field, value)}
      />,
    );
  }
  return (
    <>
      {toggle("appIconCount")}
      {toggle("notifyOutsideApp")}
      <div className="meridian-notification-kinds">{NOTIFICATION_KINDS.map(toggle)}</div>
      <p className="meridian-settings-page__aside">
        A session muted from its menu stays quiet about finishing and failing, and still tells you
        when it is waiting on you.
      </p>
    </>
  );
}
