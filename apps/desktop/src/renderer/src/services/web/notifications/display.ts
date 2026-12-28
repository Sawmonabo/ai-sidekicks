import { WEB_PUSH_ACTIVE_WAIT_LIMIT, type WebPushUpdate } from "@ai-sidekicks/contracts/attention";
import { validateMachineId, type MachineId } from "@ai-sidekicks/contracts/machine/id";
import { validateSessionId, type SessionId } from "@ai-sidekicks/contracts/session/id";
import { validateDeviceId, type DeviceId } from "@ai-sidekicks/contracts/trust-statement";
import { validateWorkflowRunId, type WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import {
  notificationRecord,
  ownedBy,
  type MachineNotifications,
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
  record: NotificationRecord,
  notice: VisibleNotice,
  decision: number,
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
    deviceId: record.deviceId,
    sessionId,
    machineId,
    ...(workflowRunId !== undefined && { workflowRunId }),
  };
  const machine = record.machines.get(machineId);
  if (!machine) throw new Error("Unlinked machine");
  const current = (await registration.getNotifications?.({ tag: collapseId }))?.find(
    (notification) => {
      const owner = destination(notification.data);
      return (
        notification.tag === collapseId &&
        owner?.deviceId === record.deviceId &&
        owner.machineId === machineId
      );
    },
  );
  const data: unknown = current?.data;
  const shown = isWireRecord(data) ? data["decision"] : undefined;
  const stale =
    (typeof shown === "number" && shown >= decision) ||
    (machine.decisions.get(collapseId) ?? 0) >= decision ||
    (notice.web && kind !== "notifyStep" && machine.liveVersion >= decision) ||
    (kind === "waitingOnYou" &&
      machine.active &&
      machine.active.version >= decision &&
      !machine.active.tags.includes(collapseId));
  if (stale) {
    if (!notice.web) return;
    // A push must display even when its alert is obsolete. Refresh the newer
    // notice in place, or open the same session without claiming it still waits.
    if (current && typeof shown === "number" && shown >= decision) {
      await registration.showNotification(current.title, { tag: collapseId, data });
    } else {
      await registration.showNotification("A session changed.", {
        ...(typeof registration.getNotifications === "function" && !current && { tag: collapseId }),
        data: { ...target, momentId, decision },
      });
    }
    return;
  }
  await registration.showNotification(
    [displayName, stateWord, machineName].filter(Boolean).join(" · "),
    { tag: collapseId, data: { ...target, momentId, kind, decision } },
  );
}

/** Only a full read proves absence. Partial push evidence retires the
 * identified wait alone, never a later use of its tag. */
export async function closeResolved(
  registration: ServiceWorkerRegistration,
  record: NotificationRecord,
  machine?: MachineId,
  update?: Reconciliation,
): Promise<void> {
  if (typeof registration.getNotifications !== "function") return;
  const notifications = await registration.getNotifications();
  for (const notification of notifications) {
    const data: unknown = notification.data;
    const target = destination(data);
    if (!target || !isWireRecord(data)) continue;
    // Only a page reconciling the whole link can remove another device's or
    // machine's old notifications. A delivery concerns its own target alone.
    if (update && (target.deviceId !== record.deviceId || machine !== target.machineId)) continue;
    if (target.deviceId !== record.deviceId || !record.machines.has(target.machineId)) {
      notification.close();
      continue;
    }
    if (!update || data["kind"] === "notifyStep") continue;
    const decision = data["decision"];
    if (typeof decision !== "number" || decision > update.version) continue;
    const waiting = data["kind"] === "waitingOnYou";
    const moment = data["momentId"];
    if ("moments" in update) {
      if (typeof moment === "string" && update.moments.get(moment) !== waiting)
        notification.close();
    } else if (waiting) {
      const { waits } = update;
      const resolved =
        waits.type === "active"
          ? !waits.collapseIds.some((tag) => tag === notification.tag)
          : waits.receipts.some(
              (wait) => wait.collapseId === notification.tag && wait.decision === decision,
            );
      if (resolved) notification.close();
    }
  }
}

/** Persist only order and badge metadata for the still-linked recipient. */
export async function recordDelivery(
  owner: NotificationRecord,
  machineId: MachineId,
  version: number,
  count: number | undefined,
  push?: { tag: string; web: WebPushUpdate },
): Promise<void> {
  const record = await notificationRecord((record) => {
    if (!ownedBy(record, owner) || record.recipient.publicKey !== owner.recipient.publicKey)
      return record;
    const machine = record.machines.get(machineId);
    if (!machine) return record;
    if (version >= machine.countVersion) {
      if (count !== undefined) machine.count = count;
      machine.countVersion = version;
    }
    if (push) {
      const { decision, waits } = push.web;
      remember(machine, push.tag, decision);
      if (waits.type === "active") {
        if (!machine.active || version > machine.active.version)
          machine.active = { version, tags: waits.collapseIds };
      } else {
        for (const wait of waits.receipts) remember(machine, wait.collapseId, wait.decision);
      }
    } else {
      machine.liveVersion = Math.max(version, machine.liveVersion);
    }
    return record;
  });
  if (ownedBy(record, owner) && count !== undefined) await badge(record);
}

export async function badge(record?: NotificationRecord): Promise<void> {
  if (typeof navigator.setAppBadge !== "function" || typeof navigator.clearAppBadge !== "function")
    return;
  let count = 0;
  if (record?.settings.appIconCount)
    for (const machine of record.machines.values()) count += machine.count;
  if (count > 0) await navigator.setAppBadge(count);
  else await navigator.clearAppBadge();
}

type Reconciliation = { version: number; moments: ReadonlyMap<string, boolean> } | WebPushUpdate;

// Remember recent decisions even if their OS banners were dismissed. Standing
// notifications carry their own decision beyond this bounded window.
function remember(machine: MachineNotifications, tag: string, decision: number): void {
  const recent = machine.decisions;
  if ((recent.get(tag) ?? 0) >= decision) return;
  recent.delete(tag);
  recent.set(tag, decision);
  if (recent.size > WEB_PUSH_ACTIVE_WAIT_LIMIT) {
    const first = recent.keys().next();
    if (!first.done) recent.delete(first.value);
  }
}
