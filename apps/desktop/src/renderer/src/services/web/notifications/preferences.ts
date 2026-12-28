// Tie the worker's independent recipient to a verified link. No account or
// channel credential enters its store. Revoking the link removes this key too.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import {
  MACHINE_SETTINGS_DEFAULTS,
  validateNotificationKindSwitches,
} from "@ai-sidekicks/contracts/machine/settings";
import {
  notificationRecord,
  ownedBy,
  withNotifications,
  type NotificationRecord,
} from "#renderer/store/persistence/web-notifications.js";
import type { WebAccount } from "../account.js";
import { whileLinked } from "../account/identity.js";
import { newRecipient } from "./sealed.js";

export function eligibleMachines(account: WebAccount): MachineId[] {
  return account
    .snapshot()
    .machines.filter((machine) => machine.remoteControl)
    .map((machine) => machine.machineId);
}

export async function linkedNotifications(account: WebAccount): Promise<NotificationRecord> {
  const { deviceId, issuer, signal } = account;
  const current = await notificationRecord();
  const machines = eligibleMachines(account);
  if (ownedBy(current, account)) {
    check(current);
    if (
      current.machines.size === machines.length &&
      machines.every((id) => current.machines.has(id))
    )
      return current;
  }
  const recipient = ownedBy(current, account) ? current.recipient : await newRecipient();
  const { appIconCount, notifyOutsideApp, kinds } = MACHINE_SETTINGS_DEFAULTS.notifications;
  const next = await whileLinked(deviceId, signal, () =>
    withNotifications(() =>
      notificationRecord((record) => {
        const active: NotificationRecord = ownedBy(record, account)
          ? record
          : {
              issuer,
              deviceId,
              recipient,
              settings: { appIconCount, notifyOutsideApp, kinds },
              machines: new Map(),
            };
        active.machines = new Map(
          eligibleMachines(account).map(
            (id) =>
              [
                id,
                active.machines.get(id) ?? {
                  count: 0,
                  countVersion: 0,
                  liveVersion: 0,
                  decisions: new Map<string, number>(),
                },
              ] as const,
          ),
        );
        return active;
      }),
    ),
  );
  if (!ownedBy(next, account)) throw new Error("Notification storage unavailable");
  check(next);
  return next;
}

function check(record: NotificationRecord): void {
  const { settings } = record;
  if (
    typeof settings?.appIconCount !== "boolean" ||
    typeof settings.notifyOutsideApp !== "boolean" ||
    !validateNotificationKindSwitches(settings.kinds) ||
    !(record.machines instanceof Map) ||
    !(record.recipient?.wrappingKey instanceof CryptoKey)
  )
    throw new Error("Unreadable browser notifications");
}
