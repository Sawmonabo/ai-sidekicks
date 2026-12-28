import type { DeviceId } from "@ai-sidekicks/contracts/trust-statement";
import {
  notificationRecord,
  withNotifications,
} from "#renderer/store/persistence/web-notifications.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import { badge } from "./display.js";

/** Called under the identity owner's lock, including when a saved device is
 * revoked before the page installs. Browser cleanup must never prevent logout. */
export async function forgetNotifications(deviceId: DeviceId): Promise<void> {
  await withNotifications(async () => {
    const state = await notificationRecord((record) =>
      record?.deviceId === deviceId ? undefined : record,
    ).catch(reportFailure);
    if (state) return;
    // The subscription can still be removed if the browser storage write failed.
    const registration = await navigator.serviceWorker?.getRegistration("/").catch(reportFailure);
    await Promise.all([
      badge().catch(reportFailure),
      registration?.pushManager
        ?.getSubscription()
        .then((subscription) => subscription?.unsubscribe())
        .catch(reportFailure),
      registration
        ?.getNotifications?.()
        .then((notices) => {
          for (const notice of notices) notice.close();
        })
        .catch(reportFailure),
    ]);
  }).catch(reportFailure);
}

function reportFailure(): undefined {
  recordRejectedRequest(
    "services/web/notifications",
    "forget",
    "Couldn't clear browser notifications",
  );
  return undefined;
}
