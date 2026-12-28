// One browser's switches, recipient and subscription. A machine gets the
// current copy on connection and on change, never another machine's settings.
import type {
  DeviceNotificationSettingsUpdateRequest,
  WebPushKeys,
} from "@ai-sidekicks/contracts/device";
import type { NotificationKind } from "@ai-sidekicks/contracts/machine/settings";
import type { NotificationPermission } from "#shared/preload-api.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { RealClock } from "#renderer/lib/clock.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { RefreshScheduler } from "#renderer/lib/reads/refresh/scheduler.js";
import { isWireRecord } from "#renderer/lib/wire/record.js";
import {
  notificationRecord,
  ownedBy,
  withNotifications,
  type NotificationSwitches,
} from "#renderer/store/persistence/web-notifications.js";
import type { AttentionReading } from "#renderer/store/attention/summary.js";
import type { WebAccount } from "./account.js";
import { whileLinked } from "./account/identity.js";
import type { WebMachine } from "./channel.js";
import {
  badge,
  closeResolved,
  destination,
  takeNotification,
  type OpenMoment,
  type Destination,
} from "./notifications/display.js";
import { eligibleMachines, linkedNotifications } from "./notifications/preferences.js";
import { followAttention, type AttentionObserver } from "./notifications/live.js";
import { BrowserSubscription, permission } from "./notifications/subscription.js";

export type DeviceSwitch = Exclude<keyof NotificationSwitches, "kinds"> | NotificationKind;
export interface BrowserPreferences {
  readonly settings: NotificationSwitches | undefined;
  readonly permission: NotificationPermission["state"];
  readonly pending: boolean;
  readonly failure: string | undefined;
  readonly refused: DeviceSwitch | undefined;
}

export class WebNotifications {
  readonly #account: WebAccount;
  readonly #open: OpenMoment;
  readonly #subscription: BrowserSubscription;
  readonly #updates = new Emitter<void>("browser notification switches");
  readonly #changes = new BroadcastChannel("sidekicks-notification-settings");
  readonly #machines = new Map<WebMachine, Observer>();
  readonly #clock = new RealClock();
  readonly #retry = new ReadRetries(this.#clock);
  readonly #refresh = new RefreshScheduler({
    clock: this.#clock,
    perform: (_reasons, round) => this.#read(round.signal),
    onError: () => this.#failed(),
  });
  readonly #unwatch: () => void;
  #state: BrowserPreferences = {
    settings: undefined,
    permission: permission(),
    pending: false,
    failure: undefined,
    refused: undefined,
  };
  #disposed = false;
  #write: { field: DeviceSwitch; value: boolean } | undefined;
  readonly #onFocus = (): void => this.#refresh.request("window-focus");
  readonly #onMessage = (event: MessageEvent<unknown>): void => {
    if (
      !event.source ||
      (event.source !== navigator.serviceWorker.controller &&
        event.source !== this.#subscription.registration?.active)
    )
      return;
    if (isWireRecord(event.data) && event.data["type"] === "pushSubscriptionChanged")
      this.#refresh.request("terminal-event");
    else this.#navigate(destination(event.data));
  };
  readonly #stop = (): void => this.dispose();
  readonly subscribe = (listener: () => void): (() => void) => this.#updates.subscribe(listener);
  readonly snapshot = (): BrowserPreferences => this.#state;

  constructor(account: WebAccount, open: OpenMoment) {
    this.#account = account;
    this.#open = open;
    this.#subscription = new BrowserSubscription(account);
    const intent = takeNotification();
    if (intent) queueMicrotask(() => this.#navigate(intent));
    let machines = JSON.stringify(eligibleMachines(account));
    this.#unwatch = account.subscribe(() => {
      const next = JSON.stringify(eligibleMachines(account));
      if (next !== machines) this.#refresh.request("terminal-event");
      machines = next;
    });
    this.#changes.onmessage = () => this.#refresh.request("terminal-event");
    account.signal.addEventListener("abort", this.#stop, { once: true });
    window.addEventListener("focus", this.#onFocus);
    navigator.serviceWorker?.addEventListener("message", this.#onMessage);
    this.#refresh.request("subscribe");
  }

  getNotificationPermission(): Promise<NotificationPermission> {
    return Promise.resolve({ state: permission() });
  }

  /** Start at the first authenticated connection. Reconnects reopen the same
   * feed and require a fresh settings handoff, even if nothing changed. */
  connected(machine: WebMachine, project: (reading: AttentionReading) => void): void {
    const observer = this.#machines.get(machine);
    if (observer) observer.last = undefined;
    else {
      const live = followAttention(
        {
          account: this.#account,
          machineId: machine.machineId,
          project,
          settings: () => this.#state.settings,
          registration: () => this.#subscription.registration,
          failed: () => this.#failed(),
        },
        machine,
      );
      this.#machines.set(machine, { ...live, last: undefined });
    }
    this.#refresh.request("reconnect");
  }

  release(machine: WebMachine): void {
    this.#machines.get(machine)?.detach();
    this.#machines.delete(machine);
  }

  choose(field: DeviceSwitch, value: boolean): void {
    if (this.#disposed || this.#state.pending) return;
    this.#write = { field, value };
    this.#publish({ pending: true, refused: undefined });
    void this.#save(field, value);
  }

  requestPermission(): void {
    if (this.#disposed || this.#state.pending || permission() !== "not-determined") return;
    this.#publish({ pending: true, failure: undefined });
    void Notification.requestPermission().then(
      () => {
        this.#publish({ permission: permission(), pending: false });
        this.#refresh.request("user-request");
      },
      () =>
        this.#publish({
          pending: false,
          permission: permission(),
          failure: "Couldn't allow notifications · Check browser settings",
        }),
    );
  }

  retry(): void {
    if (this.#write) this.choose(this.#write.field, this.#write.value);
    else {
      this.#publish({ failure: undefined });
      this.#retry.noteRead();
      this.#refresh.request("user-request");
    }
  }

  dispose(): void {
    if (this.#disposed) return;
    this.#disposed = true;
    this.#unwatch();
    this.#changes.close();
    this.#account.signal.removeEventListener("abort", this.#stop);
    navigator.serviceWorker?.removeEventListener("message", this.#onMessage);
    window.removeEventListener("focus", this.#onFocus);
    this.#refresh.dispose();
    this.#retry.cancel();
    for (const observer of this.#machines.values()) observer.detach();
    this.#machines.clear();
    this.#updates.clear();
  }

  #navigate(target: Destination | undefined): void {
    if (
      this.#disposed ||
      !target ||
      target.deviceId !== this.#account.deviceId ||
      !this.#account.links(target.machineId)
    )
      return;
    this.#open(target.machineId, target.sessionId, target.workflowRunId);
  }

  #publish(change: Partial<BrowserPreferences>): void {
    if (this.#disposed) return;
    this.#state = { ...this.#state, ...change };
    this.#updates.emit();
  }

  async #save(field: DeviceSwitch, value: boolean): Promise<void> {
    try {
      const updated = await whileLinked(this.#account.deviceId, this.#account.signal, () =>
        notificationRecord((record) => {
          if (!ownedBy(record, this.#account) || this.#disposed) return record;
          if (field === "appIconCount" || field === "notifyOutsideApp")
            record.settings = { ...record.settings, [field]: value };
          else
            record.settings = {
              ...record.settings,
              kinds: { ...record.settings.kinds, [field]: value },
            };
          return record;
        }),
      );
      if (this.#disposed) return;
      if (!ownedBy(updated, this.#account)) throw new Error("Not linked");
      this.#write = undefined;
      this.#publish({ settings: updated.settings, pending: false });
      this.#changes.postMessage("changed");
      this.#refresh.request("user-request");
    } catch {
      this.#publish({ pending: false, refused: field });
    }
  }

  async #read(signal: AbortSignal): Promise<void> {
    const account = this.#account;
    const before = this.#state.settings;
    const record = await linkedNotifications(account);
    signal.throwIfAborted();
    if (before !== this.#state.settings) return;
    const { settings } = record;
    this.#publish({ settings, permission: permission() });
    const { appIconCount, notifyOutsideApp, kinds } = settings;
    // A denied or unavailable push service must not block the bell's listener,
    // live delivery, badge updates or turning a machine's last copy off.
    const [worker, icon] = await Promise.allSettled([
      this.#subscription.register(),
      withNotifications(async () => {
        const current = await notificationRecord();
        if (ownedBy(current, account)) await badge(current);
      }),
    ]);
    signal.throwIfAborted();
    for (const [machine, observer] of this.#machines)
      if (record.machines.has(machine.machineId)) observer.ready();
    const registration = this.#subscription.registration;
    let failed = worker.status === "rejected" || icon.status === "rejected";
    let keys: WebPushKeys | undefined;
    try {
      keys = await this.#subscription.reconcile(notifyOutsideApp);
    } catch {
      failed = true;
    }
    signal.throwIfAborted();
    if (this.#state.settings !== settings) return;
    const handoff: DeviceNotificationSettingsUpdateRequest = {
      notifyOutsideTheApp: notifyOutsideApp && !!keys,
      countOnAppIcon: appIconCount,
      kinds,
      pushKey: record.recipient.publicKey,
      ...(keys && { webPushKeys: keys }),
    };
    const results = await Promise.allSettled(
      Array.from(this.#machines, async ([machine, observer]) => {
        if (machine.transportReconnect.reachability !== "reachable") return;
        const prior = observer.last;
        if (prior && JSON.stringify(prior) === JSON.stringify(handoff)) return;
        const { transportReconnect } = machine;
        const generation = transportReconnect.connection;
        await machine.updateNotificationSettings(handoff);
        if (generation === transportReconnect.connection) observer.last = handoff;
      }),
    );
    signal.throwIfAborted();
    if (registration && permission() === "granted")
      await withNotifications(async () => {
        const current = await notificationRecord();
        if (ownedBy(current, account)) await closeResolved(registration, current);
      });
    if (failed || results.some((result) => result.status === "rejected")) {
      this.#failed();
      return;
    }
    this.#retry.noteRead();
    this.#publish({ failure: undefined });
  }

  #failed(): void {
    if (this.#disposed) return;
    if (this.#retry.noteFailed(() => this.#refresh.request("timed-retry")) === "spent") {
      this.#publish({
        failure: this.#state.settings
          ? "Couldn't update notifications · Check browser settings and connection"
          : "Couldn't load notification settings · Check browser storage",
      });
    }
  }
}

interface Observer extends AttentionObserver {
  last: DeviceNotificationSettingsUpdateRequest | undefined;
}
