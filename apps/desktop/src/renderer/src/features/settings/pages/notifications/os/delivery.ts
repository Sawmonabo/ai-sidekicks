import type { OsNotificationPermissionReading } from "./permission.js";

/** Only an explicit refusal or a platform without a poster warrants a notice. */
export function deliveryFor(reading: OsNotificationPermissionReading): string | undefined {
  if (reading.kind === "unread") return undefined;
  switch (reading.state) {
    case "denied":
      return "The operating system is not allowing notifications from this app.";
    case "unsupported":
      return "This computer cannot show notifications outside the app.";
    case "granted":
    case "not-determined":
      return undefined;
  }
}
