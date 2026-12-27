// Which window a command acts in. Commands are contributed once for the app, and a chord or a
// palette row runs in the window a person is using, so a feature's mounted target is looked up
// among that window's mounts at press time. The app publishes how to read that window here.

import type { Unsubscribe } from "#shared/preload-api.js";
import { PublishedValue } from "#renderer/lib/published-value.js";

/** Publish the window used last and how to follow focus across windows. */
export function publishCommandWindow(
  readDocument: CommandWindow["readDocument"],
  subscribe?: CommandWindow["subscribe"],
): Unsubscribe {
  return commandWindows.publish({ readDocument, subscribe });
}

/** Keep open commands in step with the window they will act on. */
export function followCommandWindow(listener: () => void): Unsubscribe | undefined {
  return commandWindows.current?.subscribe?.(listener);
}

/** The document of the window a command acts in; `undefined` while no window is open. */
export function readCommandWindow(): Document | undefined {
  return commandWindows.current?.readDocument();
}

/** Resolve and invoke commands from the same element across a palette focus transfer. */
export function withCommandSource<T>(element: Element | null, action: () => T): T {
  const release = commandSources.publish(element);
  try {
    return action();
  } finally {
    release();
  }
}

/** The palette opener, or the focused control when invoked directly. */
export function readCommandSource(): Element | null | undefined {
  const opener = commandSources.current;
  return opener === undefined ? readCommandWindow()?.activeElement : opener;
}

interface CommandWindow {
  readonly readDocument: () => Document | undefined;
  readonly subscribe: ((listener: () => void) => Unsubscribe) | undefined;
}

const commandWindows = new PublishedValue<CommandWindow>();
const commandSources = new PublishedValue<Element | null>();
