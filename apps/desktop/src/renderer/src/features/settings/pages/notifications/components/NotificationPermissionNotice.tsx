// What the operating system has said about notifications, where it has said anything: the one
// place the console tells a person the machine will not raise desktop notifications.

import { type ReactNode } from "react";

import type { OsNotificationPermissionReading } from "../os/permission.js";

/**
 * Says so when the machine denied desktop notifications, and draws nothing otherwise. Not an
 * error: a person who declined made a choice, and the line names where to allow them.
 */
export function NotificationPermissionNotice(props: {
  readonly reading: OsNotificationPermissionReading;
}): ReactNode {
  const { reading } = props;
  if (reading.kind === "unread" || reading.state !== "denied") {
    return null;
  }
  return (
    <p className="meridian-settings-page__aside">
      Desktop notifications blocked · allow in system settings
    </p>
  );
}
