// A browser sign-in owns one set of device choices and a single active machine. A change
// replaces the whole console boundary, so streams and pending work cannot follow another peer.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { NavigationRequest } from "#shared/preload-api.js";
import { consoleWindowId } from "#shared/window/frame-name.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { ClockLocale } from "../platform/clock-locale.js";
import { PendingClipboardCopies } from "../platform/clipboard/pending-copies.js";
import { TransportReconnectSignal } from "../transport/reconnect.js";
import type { WebAccount } from "./account.js";
import { WebMachine } from "./channel.js";
import { createWebFiles } from "./files.js";
import { WebNotifications } from "./notifications.js";
import { WebPresence } from "./bridge/presence.js";
import { DevicePreferences } from "./bridge/device.js";
import { webApp, webNative } from "./bridge/host.js";

export const BROWSER_WINDOW_ID: string = consoleWindowId("web");

/** The selection in this tab. A disabled computer has no daemon or scoped console. */
export interface MachineSelection {
  readonly machineId: MachineId | undefined;
  readonly bridge?: PlatformBridge;
}

/** Revalidates every selection against the account's signed list before opening a channel. */
export class WebHost {
  readonly #account: WebAccount;
  readonly #appTitle = document.title;
  readonly #device: DevicePreferences;
  readonly #lifetime = new AbortController();
  readonly #app = webApp(this.#lifetime.signal);
  readonly #clock = new ClockLocale(this.#app);
  readonly #notifications: WebNotifications;
  readonly #publish: (selection: MachineSelection) => void;
  readonly #stopFollowing: () => void;
  #current: MachineSelection | undefined;
  #release: (() => void) | undefined;
  #navigate: ((request: NavigationRequest) => void) | undefined;
  #pending: { id: MachineId; request: NavigationRequest } | undefined;
  #guard: ((commit: () => void) => void) | undefined;

  /** Selecting a row never authorizes a notification held for another machine. */
  readonly select = (id: MachineId): void => this.#request(id);

  readonly close = (): void => {
    if (this.#lifetime.signal.aborted) return;
    this.#lifetime.abort();
    this.#account.signal.removeEventListener("abort", this.close);
    this.#stopFollowing();
    this.#disconnect();
    this.#notifications.dispose();
    this.#device.close();
    this.#pending = undefined;
  };

  constructor(account: WebAccount, publish: (selection: MachineSelection) => void) {
    this.#account = account;
    this.#publish = publish;
    this.#device = new DevicePreferences(account);
    this.#notifications = new WebNotifications(account, (id, sessionId, workflowRunId) => {
      const request: NavigationRequest =
        workflowRunId === undefined
          ? { kind: "session", sessionId }
          : { kind: "workflowRun", workflowRunId };
      if (!this.#current) this.#pending = { id, request };
      else this.#request(id, request);
    });
    this.#stopFollowing = account.subscribe(() => {
      if (this.#current) this.#activate(this.#current.machineId);
    });
    account.signal.addEventListener("abort", this.close, { once: true });
    void this.#device.load().then((last) => this.#activate(this.#pending?.id ?? last));
  }

  #request(id: MachineId, request?: NavigationRequest): void {
    const move = (): void => {
      if (
        this.#lifetime.signal.aborted ||
        !this.#account.snapshot().machines.some((machine) => machine.machineId === id)
      )
        return;
      if (this.#current?.machineId === id && this.#navigate && request) {
        this.#navigate(request);
        return;
      }
      this.#pending = request && { id, request };
      this.#activate(id);
    };
    if (id !== this.#current?.machineId && this.#guard) this.#guard(move);
    else move();
  }

  #activate(preferred: string | undefined): void {
    const account = this.#account;
    if (this.#lifetime.signal.aborted || account.signal.aborted) return;
    const { machines } = account.snapshot();
    const row =
      machines.find((item) => item.machineId === preferred) ??
      machines.find((item) => item.remoteControl && item.reachable) ??
      machines.find((item) => item.remoteControl) ??
      machines[0];
    const machineId = row?.machineId;
    const allowed = !!row?.remoteControl;
    if (
      this.#current &&
      this.#current.machineId === machineId &&
      !!this.#current.bridge === allowed
    )
      return;
    if (this.#pending?.id !== machineId) this.#pending = undefined;
    if (this.#current || (preferred && preferred !== machineId))
      history.replaceState(history.state, "", location.pathname + location.search);
    this.#disconnect();
    if (machineId) {
      void this.#device
        .remember(machineId)
        .catch((error) =>
          recordRejectedRequest("services/web/bridge", "machine-choice-not-saved", error),
        );
    }
    this.#current =
      allowed && machineId ? { machineId, bridge: this.#open(machineId) } : { machineId };
    this.#publish(this.#current);
  }

  #open(machineId: MachineId): PlatformBridge {
    const machine = new WebMachine(this.#account, machineId);
    const presence = new WebPresence(machine);
    const files = createWebFiles();
    const bridge: PlatformBridge = {
      source: "web",
      web: {
        account: this.#account,
        machine,
        presence,
        select: this.select,
        guardSwitch: (guard) => {
          this.#guard = guard;
          return () => {
            if (this.#guard === guard) this.#guard = undefined;
          };
        },
      },
      files,
      webNotifications: this.#notifications,
      app: this.#app,
      clockLocale: this.#clock,
      pendingClipboardCopies: new PendingClipboardCopies(),
      transportReconnect: new TransportReconnectSignal(),
      keyboardMap: this.#device.keyboardMap,
      machineSettings: this.#device.settings(machine.machineSettings),
      native: {
        ...webNative(this.#notifications, () => machine.listEditors()),
        saveFile: files.saveFile,
      },
      daemon: machine.daemon,
      window: {
        lastUsedWindowId: BROWSER_WINDOW_ID,
        ...this.#device.appearance,
        bringForward: async () => window.focus(),
        subscribeToNavigationRequest: (handler) => {
          this.#navigate = handler;
          if (this.#pending?.id === machineId) {
            const { request } = this.#pending;
            this.#pending = undefined;
            handler(request);
          }
          return () => {
            if (this.#navigate === handler) this.#navigate = undefined;
          };
        },
      },
    };
    const stop = this.#notifications.observe(machine, bridge);
    this.#release = () => {
      stop();
      presence.close();
      files.close();
      machine.close();
    };
    return bridge;
  }

  #disconnect(): void {
    this.#release?.();
    document.title = this.#appTitle;
    this.#release = undefined;
    this.#navigate = undefined;
    this.#guard = undefined;
  }
}
