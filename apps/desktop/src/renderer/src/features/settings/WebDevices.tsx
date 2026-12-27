import { lazy, Suspense, useState, useSyncExternalStore, type ReactNode } from "react";
import { LiveAnnouncerProvider } from "#renderer/components/LiveAnnouncer/LiveAnnouncerProvider.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { RealClock } from "#renderer/lib/clock.js";
import type { WebAccount } from "#renderer/services/web/account.js";
import type { ClockLocale } from "#renderer/services/platform/clock-locale.js";
import type { LinkedSettingsTarget } from "#renderer/services/platform/bridge.js";

const AccountDevices = lazy(async () => {
  const [view] = await Promise.all([
    import("./pages/devices/Body.js"),
    import("./settings-page.css"),
  ]);
  return { default: view.AccountDevices };
});

/** A signed-in browser can still reach its own account with no selected computer. */
export function WebDevices({
  account,
  clockLocale,
  settingsTarget,
}: {
  readonly account: WebAccount;
  readonly clockLocale: ClockLocale;
  readonly settingsTarget: LinkedSettingsTarget;
}): ReactNode {
  const [clock] = useState(() => new RealClock());
  const locale = useSyncExternalStore(
    (listener) => clockLocale.subscribe(listener),
    () => clockLocale.current,
  );
  return (
    <LiveAnnouncerProvider clock={clock}>
      <Suspense fallback={<LoadingNotice clock={clock} title="Loading…" />}>
        <AccountDevices
          account={account}
          clock={clock}
          locale={locale}
          settingsTarget={settingsTarget}
        />
      </Suspense>
    </LiveAnnouncerProvider>
  );
}
