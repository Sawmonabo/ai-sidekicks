// A browser sign-in owns one set of device choices and a single active machine. A change
// replaces the whole console boundary, so streams and pending work cannot follow another peer.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import type { NavigationRequest } from "#shared/preload-api.js";
import { consoleWindowId } from "#shared/window/frame-name.js";
import { recordRejectedRequest } from "#renderer/lib/diagnostic-capture/rejected-request-record.js";
import type {
  LinkedSettingsTarget,
  MachineDestination,
  PlatformBridge,
} from "../platform/bridge.js";
import { ClockLocale } from "../platform/clock-locale.js";
import { PendingClipboardCopies } from "../platform/clipboard/pending-copies.js";
import { DEFAULT_ROUTE, formatRoute, parseRoute, type AppRoute } from "#renderer/routing/routes.js";
import type { WebAccount } from "./account.js";
import type { WebMachine } from "./channel.js";
import { createWebFiles } from "./files.js";
import { WebNotifications } from "./notifications.js";
import { LinkedMachines } from "./bridge/machines.js";
import { DevicePreferences } from "./bridge/device.js";
import { BROWSER_PICKS_FOLDERS, webApp, webNative } from "./bridge/host.js";

export const BROWSER_WINDOW_ID: string = consoleWindowId("web");

/** The selection in this tab. A disabled computer has no daemon or scoped console. */
export interface MachineSelection {
  readonly machineId: MachineId | undefined;
  readonly bridge?: PlatformBridge;
  readonly addressIssue?: { readonly retry?: () => void };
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
  readonly #machines: LinkedMachines;
  #intent: AbortController | undefined;
  readonly #publish: (selection: MachineSelection) => void;
  readonly #stopFollowing: () => void;
  #current: MachineSelection | undefined;
  #release: (() => void) | undefined;
  #navigate: ((request: NavigationRequest) => void) | undefined;
  #pending: { id: MachineId; request: NavigationRequest } | undefined;
  #guard: ((commit: () => void) => void) | undefined;

  readonly dismissAddress = (): void => {
    const current = this.#current;
    if (!current?.addressIssue) return;
    const selection = {
      machineId: current.machineId,
      ...(current.bridge && { bridge: current.bridge }),
    };
    this.#current = selection;
    this.#publish(selection);
  };

  /** Selecting a row never authorizes a notification held for another machine. */
  readonly select = (id: MachineId): void => this.#request(id);

  /** A card may borrow an existing authenticated machine, never open or select one. */
  readonly settingsTarget: LinkedSettingsTarget = (id) => {
    if (this.#lifetime.signal.aborted || !this.#account.links(id)) return;
    const machine = this.#machines.get(id);
    if (!machine) return;
    const selected = this.#current?.bridge;
    return selected?.web?.machine === machine ? selected : machine;
  };

  readonly close = (): void => {
    if (this.#lifetime.signal.aborted) return;
    this.#lifetime.abort();
    this.#account.signal.removeEventListener("abort", this.close);
    this.#stopFollowing();
    this.#disconnect();
    this.#machines.close();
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
    this.#machines = new LinkedMachines(account, this.#notifications);
    this.#stopFollowing = account.subscribe(() => {
      this.#machines.sync();
      if (this.#current) this.#activate(this.#current.machineId);
    });
    account.signal.addEventListener("abort", this.close, { once: true });
    void this.#device.load().then((last) => this.#start(last));
  }

  get clockLocale(): ClockLocale {
    return this.#clock;
  }

  #start(last: string | undefined): void {
    if (this.#lifetime.signal.aborted) return;
    const hash = location.hash;
    const route = parseRoute(hash);
    if (this.#pending || route.kind !== "session") {
      if (this.#pending && route.kind === "session")
        history.replaceState(history.state, "", location.pathname + location.search);
      this.#activate(this.#pending?.id ?? last);
      return;
    }
    // No frame may read the session until the owner answers. A new address
    // or a notification arriving during boot takes precedence.
    this.#find(route, (id, failed) => {
      if (this.#pending || location.hash !== hash) {
        this.#start(last);
        return;
      }
      if (id) {
        this.#activate(id, route);
        return;
      }
      history.replaceState(history.state, "", location.pathname + location.search);
      this.#activate(last);
      this.#issue(
        failed
          ? () => {
              location.hash = formatRoute(route);
            }
          : undefined,
      );
    });
  }

  #address(route: Extract<AppRoute, { kind: "session" }>, here: () => void): void {
    this.#find(route, (id, failed) => {
      if (!id) this.#issue(failed ? () => this.#address(route, here) : undefined);
      else if (id === this.#current?.machineId) here();
      else this.#request(id, undefined, route);
    });
  }

  #find(
    route: Extract<AppRoute, { kind: "session" }>,
    show: (id: MachineId | undefined, failed: boolean) => void,
  ): void {
    this.#cancel();
    const lookup = new AbortController();
    this.#intent = lookup;
    void this.#machines.locate(route.sessionId, lookup.signal).then(
      (id) => {
        if (!lookup.signal.aborted) {
          if (id && (!this.#machines.get(id) || !this.#account.links(id))) show(undefined, true);
          else show(id, false);
        }
      },
      () => {
        if (!lookup.signal.aborted) show(undefined, true);
      },
    );
  }

  #issue(retry: (() => void) | undefined): void {
    if (!this.#current) return;
    this.#current = { ...this.#current, addressIssue: retry ? { retry } : {} };
    this.#publish(this.#current);
  }

  #cancel(): void {
    this.#intent?.abort();
    this.#intent = undefined;
    if (!this.#lifetime.signal.aborted) this.dismissAddress();
  }

  #request(id: MachineId, request?: NavigationRequest, route?: MachineDestination): void {
    this.#cancel();
    const intent = new AbortController();
    this.#intent = intent;
    const target = this.#machines.get(id);
    const move = (): void => {
      if (
        this.#lifetime.signal.aborted ||
        intent.signal.aborted ||
        ((request || route) && (!target || this.#machines.get(id) !== target)) ||
        !this.#account.snapshot().machines.some((machine) => machine.machineId === id)
      )
        return;
      if (this.#current?.machineId === id && this.#navigate && request) {
        this.#navigate(request);
        return;
      }
      this.#pending = request && { id, request };
      this.#activate(id, route);
    };
    if (id !== this.#current?.machineId && this.#guard) this.#guard(move);
    else move();
  }

  #activate(preferred: string | undefined, route?: MachineDestination): void {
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
    if (route)
      history.replaceState(
        history.state,
        "",
        formatRoute(route.kind === "newSession" ? DEFAULT_ROUTE : route),
      );
    else if (this.#current || (preferred && preferred !== machineId))
      history.replaceState(history.state, "", location.pathname + location.search);
    this.#disconnect();
    if (machineId) {
      void this.#device
        .remember(machineId)
        .catch((error) =>
          recordRejectedRequest("services/web/bridge", "machine-choice-not-saved", error),
        );
    }
    const machine = machineId && this.#machines.get(machineId);
    this.#current = machine
      ? { machineId, bridge: this.#open(machine, route?.kind === "newSession") }
      : { machineId };
    this.#publish(this.#current);
  }

  #open(machine: WebMachine, startWithPicker: boolean): PlatformBridge {
    const { machineId } = machine;
    const view = new AbortController();
    const files = createWebFiles();
    const bridge: PlatformBridge = {
      source: "web",
      remote: { machineId, view: view.signal },
      machines: {
        select: (id) => {
          if (!view.signal.aborted) this.select(id);
        },
        current: machineId,
        startWithPicker,
        bell: this.#machines,
        sessionOwners: this.#machines.sessionOwners,
        openOn: (id, route) => {
          if (!view.signal.aborted) this.#request(id, undefined, route);
        },
        openAddress: (route, here) => {
          if (!view.signal.aborted) this.#address(route, here);
        },
        cancelAddress: () => {
          if (!view.signal.aborted) this.#cancel();
        },
      },
      web: {
        account: this.#account,
        machine,
        settingsTarget: this.settingsTarget,
        canPickFolder: BROWSER_PICKS_FOLDERS,
        guardSwitch: (guard) => {
          if (view.signal.aborted) return () => undefined;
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
      transportReconnect: machine.transportReconnect,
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
          if (view.signal.aborted) return () => undefined;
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
    this.#release = () => {
      view.abort();
      files.close();
    };
    return bridge;
  }

  #disconnect(): void {
    this.#cancel();
    this.#release?.();
    document.title = this.#appTitle;
    this.#release = undefined;
    this.#navigate = undefined;
    this.#guard = undefined;
  }
}
