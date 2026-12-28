// Worker storage is separate from the device's proof and channel credentials.
// Only the push recipient key, this device's settings, per-machine badge and
// bounded delivery ordering survive page closure. Notification text stays with the OS.
import { openDB, type DBSchema } from "idb";
import type { SiteOrigin } from "@ai-sidekicks/contracts/browser";
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { NotificationSettings } from "@ai-sidekicks/contracts/machine/settings";
import type { DeviceId } from "@ai-sidekicks/contracts/trust-statement";

const DATABASE = "sidekicks-web-notifications";

export type NotificationSwitches = Pick<
  NotificationSettings,
  "appIconCount" | "notifyOutsideApp" | "kinds"
>;

export interface NotificationOwner {
  readonly issuer: SiteOrigin;
  readonly deviceId: DeviceId;
}

export interface PushRecipient {
  readonly publicKey: string;
  readonly wrappingKey: CryptoKey;
  readonly nonce: Uint8Array<ArrayBuffer>;
  readonly encrypted: ArrayBuffer;
}

export interface NotificationRecord extends NotificationOwner {
  readonly recipient: PushRecipient;
  settings: NotificationSwitches;
  machines: Map<MachineId, MachineNotifications>;
}

export interface MachineNotifications {
  count: number;
  countVersion: number;
  liveVersion: number;
  active?: { version: number; tags: readonly string[] };
  decisions: Map<string, number>;
}

/** Serialize OS replacement and cleanup with link changes across the page and worker.
 * IndexedDB transactions alone cannot span a notification API call. */
export function withNotifications<T>(work: () => Promise<T>): Promise<T> {
  return navigator.locks.request(DATABASE, work);
}

export function ownedBy(
  record: NotificationRecord | undefined,
  owner: NotificationOwner,
): record is NotificationRecord {
  return record?.deviceId === owner.deviceId && record.issuer === owner.issuer;
}

/** Serialize read-modify-write across tabs and the worker. A stale writer must
 * never overwrite settings changed by another tab or recreate a signed-out key. */
export async function notificationRecord(
  change?: (current: NotificationRecord | undefined) => NotificationRecord | undefined,
): Promise<NotificationRecord | undefined> {
  const db = await openDB<Notifications>(DATABASE, 1, {
    upgrade(database) {
      database.createObjectStore("device");
    },
  });
  try {
    if (!change) return await db.get("device", "linked");
    const transaction = db.transaction("device", "readwrite");
    const current = await transaction.store.get("linked");
    const next = change(current);
    if (next) await transaction.store.put(next, "linked");
    else if (current) await transaction.store.delete("linked");
    await transaction.done;
    return next;
  } finally {
    db.close();
  }
}

interface Notifications extends DBSchema {
  device: { key: "linked"; value: NotificationRecord };
}
