// A device shows one computer in all of its windows. Keep the directory and underlying
// connections alive across choices, but retire each view and its pending navigation.
import type { MachineId } from "@ai-sidekicks/contracts/machine/id";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { formatWireString } from "#renderer/lib/wire/figures.js";
import type { AppToastSource, ToastQueue } from "#renderer/store/window/toasts.js";
import type { MachineBell } from "#renderer/store/attention/bell.js";
import { DEFAULT_ROUTE, formatRoute, type AppRoute } from "#renderer/routing/routes.js";
import type {
  MachineDestination,
  MachineNavigation,
  PlatformBridge,
} from "#renderer/services/platform/bridge.js";
import type { OpenWindows } from "#renderer/services/window/open-windows.js";
import { isConsoleWindowId } from "#shared/window/frame-name.js";
import type { WindowStores } from "./stores.js";

/** One selection, shared by every frame in the console document. */
export class DesktopSelection implements MachineNavigation {
  readonly bridge: PlatformBridge;
  readonly generation: number;
  readonly route: AppRoute;
  readonly startWithPicker: boolean;
  readonly #displayed: Set<AppToastSource>;
  readonly #desktop: NonNullable<PlatformBridge["desktop"]>;
  readonly #change: (next: DesktopSelection) => void;
  readonly #view = new AbortController();
  readonly #target: PlatformBridge;
  #address: AbortController | undefined;
  #windows: WindowStores | undefined;
  #guard: ((commit: () => void) => void) | undefined;
  #handoff: AppRoute | undefined;

  readonly select = (id: MachineId): void => this.#request(id);
  constructor(
    desktop: NonNullable<PlatformBridge["desktop"]>,
    change: (next: DesktopSelection) => void,
    target: PlatformBridge = desktop.local,
    generation = 0,
    route: MachineDestination = DEFAULT_ROUTE,
    displayed: Set<AppToastSource> = new Set(),
  ) {
    this.#displayed = displayed;
    this.generation = generation;
    this.startWithPicker = route.kind === "newSession";
    this.route = route.kind === "newSession" ? DEFAULT_ROUTE : route;
    this.#desktop = desktop;
    this.#change = change;
    this.#target = target;
    this.bridge = {
      ...target,
      desktop,
      machines: this,
      ...(target.remote && {
        remote: {
          machineId: target.remote.machineId,
          view: AbortSignal.any([target.remote.view, this.#view.signal]),
        },
      }),
    };
  }

  get retired(): boolean {
    return this.#view.signal.aborted;
  }

  get localId(): MachineId | undefined {
    return this.#desktop.directory.snapshot().localId;
  }

  get current(): MachineId | undefined {
    return this.#target.remote?.machineId ?? this.localId;
  }

  get bell(): MachineNavigation["bell"] {
    return this.#desktop.directory.bell;
  }

  get sessionOwners(): MachineNavigation["sessionOwners"] {
    return this.#desktop.directory.sessionOwners;
  }

  /** A cross-machine notification already identified its source. */
  openOn(id: MachineId, route: MachineDestination): void {
    this.#request(id, route);
  }

  /** Pasted addresses have no such authority. Only an actual session owner can open one. */
  openAddress(route: Extract<AppRoute, { kind: "session" }>, here: () => void): void {
    if (!this.#windows) return;
    this.cancelAddress();
    const address = new AbortController();
    this.#address = address;
    void this.#desktop.directory.locate(route.sessionId, address.signal).then(
      (id) => {
        if (address.signal.aborted) return;
        if (!id) this.#failure("That session is not here.");
        else if (id === this.current) here();
        else this.#request(id, route);
      },
      () => {
        if (!address.signal.aborted) this.#failure("Couldn’t check the session address.");
      },
    );
  }

  cancelAddress(): void {
    this.#address?.abort();
    this.#address = undefined;
  }

  /** Losing authority always releases the selected computer, including during an edit. */
  bind(windows: WindowStores, guard: (commit: () => void) => void): () => void {
    this.#windows = windows;
    this.#guard = guard;
    const signal = this.#target.remote?.view;
    const revoked = (): void => this.#replace(this.#desktop.local);
    signal?.addEventListener("abort", revoked, { once: true });
    const release = watchApprovals(this.bell, windows.toasts, this.#displayed);
    if (signal?.aborted) revoked();
    return () => {
      release();
      signal?.removeEventListener("abort", revoked);
      this.cancelAddress();
      this.#windows = undefined;
      this.#guard = undefined;
    };
  }

  /** Close detached panes after the old stores stop listening, so their sessions cannot
   * return to another machine. Seed each retained window before its new store reads it. */
  release(windows: OpenWindows): void {
    if (!this.#handoff) {
      windows.closeAll();
      return;
    }
    let first = true;
    for (const { windowId, window } of windows.list()) {
      if (!isConsoleWindowId(windowId)) {
        windows.close(windowId);
        continue;
      }
      const hash = formatRoute(first ? this.#handoff : DEFAULT_ROUTE);
      window.history.replaceState(null, "", new URL(hash, window.location.href).href);
      first = false;
    }
  }

  #request(id: MachineId, route?: MachineDestination): void {
    if (!this.#guard || this.#view.signal.aborted) return;
    this.cancelAddress();
    if (id === this.current) return;
    const target = this.#resolve(id);
    if (!target || target.remote?.view.aborted) {
      this.#failure("Remote Control is unavailable on that computer.");
      return;
    }
    const intent = new AbortController();
    this.#address = intent;
    this.#guard(() => {
      if (intent.signal.aborted) return;
      if (target === this.#resolve(id) && !target.remote?.view.aborted)
        this.#replace(target, route);
      else this.#failure("Remote Control is unavailable on that computer.");
    });
  }

  #resolve(id: MachineId): PlatformBridge | undefined {
    const { directory, local } = this.#desktop;
    return id === directory.snapshot().localId ? local : directory.forMachine(id);
  }

  #replace(target: PlatformBridge, route: MachineDestination = DEFAULT_ROUTE): void {
    if (this.#handoff) return;
    this.#handoff = route.kind === "newSession" ? DEFAULT_ROUTE : route;
    this.cancelAddress();
    this.#view.abort();
    this.#change(
      new DesktopSelection(
        this.#desktop,
        this.#change,
        target,
        this.generation + 1,
        route,
        this.#displayed,
      ),
    );
  }

  #failure(title: string): void {
    this.#windows?.lastConsole()?.store.showFailure(title);
  }
}

/** Keep only displayed, still outstanding event identities across selections. Never copy
 * the old view's toast stack, names, or actions into the next computer's stores. */
function watchApprovals(
  bell: MachineBell,
  toasts: ToastQueue,
  displayed: Set<AppToastSource>,
): () => void {
  const published = new Set<AppToastSource>();
  const sync = (): void => {
    const reading = bell.snapshot();
    if (reading.phase !== "read") {
      for (const source of published) toasts.withdraw(source);
      published.clear();
      return;
    }
    const pending = new Set<AppToastSource>();
    const available = new Set<AppToastSource>();
    for (const item of reading.summary.waiting) {
      if (item.trigger !== "pendingApproval") continue;
      const machine = reading.sources?.get(item);
      if (!machine) continue;
      const { machineId, name } = machine;
      const { sessionId, sourceEventId } = item;
      const source: AppToastSource = `approval:${structuralKey([machineId, sessionId, sourceEventId])}`;
      pending.add(source);
      if (!machine.machineBehind || !name || (displayed.has(source) && !published.has(source)))
        continue;
      available.add(source);
      published.add(source);
      toasts.publish({
        source,
        revision: sourceEventId,
        title: "Can't answer from this computer",
        detail: `Update the app on ${formatWireString(name)}`,
        ink: "settled",
        leaving: { kind: "close" },
        target: { machineId, sessionId, name: formatWireString(item.displayName) },
        onDisplayed: () => {
          if (published.has(source)) displayed.add(source);
        },
      });
    }
    for (const source of displayed) if (!pending.has(source)) displayed.delete(source);
    for (const source of published) {
      if (available.has(source)) continue;
      published.delete(source);
      toasts.withdraw(source);
    }
  };
  const release = bell.subscribe(sync);
  sync();
  return release;
}
