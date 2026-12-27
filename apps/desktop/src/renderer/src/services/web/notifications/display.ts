import { validateMachineId, type MachineId } from "@ai-sidekicks/contracts/machine/id";
import { validateSessionId, type SessionId } from "@ai-sidekicks/contracts/session/id";
import { validateDeviceId, type DeviceId } from "@ai-sidekicks/contracts/trust-statement";
import { validateWorkflowRunId, type WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import {
  notificationRecord,
  ownedBy,
  type NotificationOwner,
  type NotificationRecord,
} from "#renderer/store/persistence/web-notifications.js";
import { decoded, urlText, utf8 } from "../encoding.js";
import type { VisibleNotice } from "./sealed.js";

export type OpenMoment = (machine: MachineId, session: SessionId, workflow?: WorkflowRunId) => void;

export interface Destination {
  type: "openNotification";
  deviceId: DeviceId;
  machineId: MachineId;
  sessionId: SessionId;
  workflowRunId?: WorkflowRunId;
}

const FRAGMENT = "#notification=";

export function destination(data: unknown): Destination | undefined {
  if (!isWireRecord(data) || data["type"] !== "openNotification") return;
  const { deviceId, machineId, sessionId, workflowRunId } = data;
  if (
    !validateDeviceId(deviceId) ||
    !validateMachineId(machineId) ||
    !validateSessionId(sessionId) ||
    (workflowRunId !== undefined && !validateWorkflowRunId(workflowRunId))
  )
    return;
  return {
    type: "openNotification",
    deviceId,
    machineId,
    sessionId,
    ...(workflowRunId !== undefined && { workflowRunId }),
  };
}

export function notificationFragment(target: Destination): string {
  return FRAGMENT + urlText(utf8(JSON.stringify(target)));
}

export function takeNotification(): Destination | undefined {
  const fragment = location.hash;
  if (!fragment.startsWith(FRAGMENT)) return;
  history.replaceState(history.state, "", location.pathname + location.search);
  try {
    return destination(
      JSON.parse(
        new TextDecoder("utf-8", { fatal: true }).decode(
          decoded(fragment.slice(FRAGMENT.length), true),
        ),
      ),
    );
  } catch {
    return;
  }
}

/** Never persist a session or its text. The OS holds only the public label,
 * the shared replacement tag and the identifiers required to open or close it. */
export async function show(
  registration: ServiceWorkerRegistration,
  deviceId: DeviceId,
  notice: VisibleNotice,
): Promise<void> {
  const {
    sessionId,
    machineId,
    workflowRunId,
    collapseId,
    displayName,
    stateWord,
    kind,
    momentId,
    machineName,
  } = notice;
  const target: Destination = {
    type: "openNotification",
    deviceId,
    sessionId,
    machineId,
    ...(workflowRunId !== undefined && { workflowRunId }),
  };
  await registration.showNotification(
    [displayName, stateWord, machineName].filter(Boolean).join(" · "),
    { tag: collapseId, data: { ...target, momentId, kind } },
  );
}

/** A visible push can establish that no waits remain on one machine. A live
 * projection can also identify the individual moments and their replacements. */
export async function closeResolved(
  registration: ServiceWorkerRegistration,
  record: NotificationRecord,
  machine?: MachineId,
  moments?: ReadonlyMap<string, boolean>,
): Promise<void> {
  if (typeof registration.getNotifications !== "function") return;
  const notifications = await registration.getNotifications();
  for (const notification of notifications) {
    const data: unknown = notification.data;
    const target = destination(data);
    if (!target || !isWireRecord(data)) continue;
    if (target.deviceId !== record.deviceId || !record.counts.has(target.machineId)) {
      notification.close();
      continue;
    }
    if (machine !== target.machineId || data["kind"] === "notifyStep") continue;
    const waiting = data["kind"] === "waitingOnYou";
    const moment = data["momentId"];
    if (
      moments === undefined
        ? waiting
        : typeof moment === "string" && moments.get(moment) !== waiting
    )
      notification.close();
  }
}

export async function setCount(
  owner: NotificationOwner,
  machine: MachineId,
  count: number,
): Promise<void> {
  const record = await notificationRecord((record) => {
    if (ownedBy(record, owner) && record.counts.has(machine)) record.counts.set(machine, count);
    return record;
  });
  if (ownedBy(record, owner)) await badge(record);
}

export async function badge(record?: NotificationRecord): Promise<void> {
  if (typeof navigator.setAppBadge !== "function" || typeof navigator.clearAppBadge !== "function")
    return;
  let count = 0;
  if (record?.settings.appIconCount) for (const waiting of record.counts.values()) count += waiting;
  if (count > 0) await navigator.setAppBadge(count);
  else await navigator.clearAppBadge();
}
