import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import type { ReactNode } from "react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useOsNotificationPermission } from "../os/permission.js";
import { deliveryFor } from "../os/delivery.js";

/** Permission applies to system banners alone. Leave every preference available. */
export function NotificationPermissionNotice({
  bridge,
}: {
  readonly bridge: PlatformBridge;
}): ReactNode {
  const permission = useOsNotificationPermission(
    bridge,
    async () => (await bridge.native.getNotificationPermission()).state,
  );
  const notice = deliveryFor(permission);
  return notice === undefined ? null : (
    <AnnouncedLine
      element="p"
      className="meridian-settings-page__aside"
      words={`${notice} The bell and the count inside the app keep working.`}
      politeness="polite"
    />
  );
}
