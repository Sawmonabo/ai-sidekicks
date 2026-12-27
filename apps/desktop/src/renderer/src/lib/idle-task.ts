// Background work that can wait for the browser to be idle. When idle callbacks are unavailable,
// timed work gets its usual deadline. Speculative work specifies its own fallback delay.

/** Arm and cancel a callback through the same window and the same scheduling API. */
export interface IdleTasks {
  schedule(task: IdleRequestCallback): number;
  cancel(handle: number): void;
}

/** Wait at most the given time for an idle moment, including in a window painting every frame. */
export function queueIdleTaskIn(
  view: Window,
  task: IdleRequestCallback,
  timeoutMs: number = IDLE_WAIT_MS,
): () => void {
  const idle = idleTasksIn(view, timeoutMs, { timeout: timeoutMs });
  let canceled = false;
  const handle = idle.schedule((deadline) => {
    if (!canceled) task(deadline);
  });
  return () => {
    canceled = true;
    idle.cancel(handle);
  };
}

/** Without a deadline, a busy browser can defer speculative work indefinitely. */
export function idleTasksIn(
  view: Pick<Window, "requestIdleCallback" | "cancelIdleCallback" | "setTimeout" | "clearTimeout">,
  fallbackMs: number,
  options?: IdleRequestOptions,
): IdleTasks {
  if (
    typeof view.requestIdleCallback === "function" &&
    (options !== undefined || typeof view.cancelIdleCallback === "function")
  ) {
    return {
      schedule: (task) => view.requestIdleCallback(task, options),
      cancel: (handle) => view.cancelIdleCallback?.(handle),
    };
  }
  return {
    schedule: (task) =>
      view.setTimeout(() => task({ didTimeout: true, timeRemaining: () => 0 }), fallbackMs),
    cancel: (handle) => view.clearTimeout(handle),
  };
}

/** A slice waiting for a paint gets at most this long before working by its own clock. */
const IDLE_WAIT_MS = 50;
