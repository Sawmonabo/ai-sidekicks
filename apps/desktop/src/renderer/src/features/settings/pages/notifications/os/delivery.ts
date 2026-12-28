import type { OsNotificationPermissionReading } from "./permission.js";

const IN_APP_NOTICE = "Bell and count still work";

/** Only an explicit refusal or a platform without a poster warrants a notice. */
export function deliveryFor(reading: OsNotificationPermissionReading): string | undefined {
  if (reading.kind === "unread") return undefined;
  switch (reading.state) {
    case "denied":
      return `Desktop notifications blocked · Allow in system settings · ${IN_APP_NOTICE}`;
    case "unsupported":
      return `Desktop notifications unavailable · ${IN_APP_NOTICE}`;
    case "granted":
    case "not-determined":
      return undefined;
  }
}
