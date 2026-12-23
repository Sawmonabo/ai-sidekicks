// Output flow is shared across the bridge. Input belongs to a pane's own subscription.
// Reuse a closed pane's queue when a shell moves, keeping unsent keys ahead of new input.

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { TerminalId } from "@ai-sidekicks/contracts/terminal";

import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openShellInput } from "#renderer/services/daemon/terminal/input.js";
import {
  followShellOutput,
  type ShellOutputSubject,
} from "#renderer/services/daemon/terminal/output.js";
import { ShellInputBinding } from "./input-binding.js";

/** One shell as every pane over one bridge shares it. */
export class BridgeShell {
  readonly #inputs = new Set<ShellInputBinding>();
  readonly #bridge: PlatformBridge;
  readonly #shell: ShellOutputSubject;
  readonly #onForgotten: () => void;
  #behindPaneCount = 0;

  /** The shell `shell` over `bridge`, calling `onForgotten` once no pane uses it. */
  public constructor(bridge: PlatformBridge, shell: ShellOutputSubject, onForgotten: () => void) {
    this.#onForgotten = onForgotten;
    this.#bridge = bridge;
    this.#shell = shell;
  }

  /** Reserve a separate input for each pane that follows this shell. */
  public acquireInput(): ShellInputBinding {
    for (const input of this.#inputs) {
      if (!input.isFollowed) return input;
    }
    const bridge = this.#bridge;
    const shell = this.#shell;
    const binding = new ShellInputBinding(
      (outputSubscriptionId, listener) => openShellInput(bridge, outputSubscriptionId, listener),
      (onDelivery) => followShellOutput(bridge, { ...shell, sendOnly: true }, onDelivery),
      () => {
        if (binding.isIdle) this.#inputs.delete(binding);
        this.#forgetWhenIdle();
      },
    );
    this.#inputs.add(binding);
    return binding;
  }

  /** Discard input for every subscription once the shell disappears. */
  public dropHeld(): void {
    for (const input of this.#inputs) input.dropHeld();
  }

  /**
   * Note one pane falling behind or catching up, and answer the bridge's state when it changes:
   * `true` once the first pane falls behind, `false` once the last catches up.
   */
  public noteBehind(isBehind: boolean): boolean | undefined {
    const wasBehind = this.#behindPaneCount > 0;
    this.#behindPaneCount += isBehind ? 1 : -1;
    const isBridgeBehind = this.#behindPaneCount > 0;
    this.#forgetWhenIdle();
    return wasBehind === isBridgeBehind ? undefined : isBridgeBehind;
  }

  #forgetWhenIdle(): void {
    if (this.#behindPaneCount === 0 && this.#inputs.size === 0) {
      this.#onForgotten();
    }
  }
}

/** The shell as every pane over `bridge` shares it. */
export function bridgeShellFor(bridge: PlatformBridge, shell: ShellOutputSubject): BridgeShell {
  return bridgeShells.shellFor(bridge, shell);
}

/**
 * Let go of what is held for each of the session's shells over `bridge` that its shell list no
 * longer has, as for a shell found gone.
 */
export function forgetUnlistedShells(
  bridge: PlatformBridge,
  sessionId: SessionId,
  listedTerminalIds: readonly TerminalId[],
): void {
  bridgeShells.forgetUnlisted(bridge, sessionId, listedTerminalIds);
}

/**
 * Every bridge's shells, by the bridge their streams ride and then by session and shell. One bridge
 * serves the app, so its shells live as long as their use does; the `WeakMap` keeps a test's own
 * bridge from sharing another's.
 */
class BridgeShells {
  readonly #byBridge = new WeakMap<PlatformBridge, Map<string, HeldBridgeShell>>();

  public shellFor(bridge: PlatformBridge, shell: ShellOutputSubject): BridgeShell {
    let shells = this.#byBridge.get(bridge);
    if (shells === undefined) {
      shells = new Map<string, HeldBridgeShell>();
      this.#byBridge.set(bridge, shells);
    }
    const shellKey = `${shell.sessionId} ${shell.terminalId}`;
    const held = shells.get(shellKey);
    if (held !== undefined) {
      return held.shell;
    }
    const forThisBridge = shells;
    const created: HeldBridgeShell = {
      subject: shell,
      shell: new BridgeShell(bridge, shell, () => {
        if (forThisBridge.get(shellKey) === created) {
          forThisBridge.delete(shellKey);
        }
      }),
    };
    shells.set(shellKey, created);
    return created.shell;
  }

  public forgetUnlisted(
    bridge: PlatformBridge,
    sessionId: SessionId,
    listedTerminalIds: readonly TerminalId[],
  ): void {
    const shells = this.#byBridge.get(bridge);
    if (shells === undefined) {
      return;
    }
    for (const { subject, shell } of [...shells.values()]) {
      if (subject.sessionId === sessionId && !listedTerminalIds.includes(subject.terminalId)) {
        shell.dropHeld();
      }
    }
  }
}

/** One shell the map holds, with the subject it was made for. */
interface HeldBridgeShell {
  readonly subject: ShellOutputSubject;
  readonly shell: BridgeShell;
}

const bridgeShells = new BridgeShells();
