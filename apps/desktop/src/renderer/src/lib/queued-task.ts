/**
 * Give the window or worker a separate user-visible turn. A posted message also yields
 * between repeated slices on browsers without the scheduler, without nested timer clamping.
 * The caller's task still owns its stop check and any asynchronous result or failure.
 */
export function queueTaskIn<Result>(
  owner: Pick<Window, "scheduler">,
  task: () => Result | Promise<Result>,
): Promise<Result> {
  if (typeof owner.scheduler?.postTask === "function") {
    return owner.scheduler.postTask(task, { priority: "user-visible" });
  }
  return new Promise<Result>((resolve, reject) => {
    const { port1, port2 } = new MessageChannel();
    port1.onmessage = () => {
      port1.close();
      port2.close();
      try {
        resolve(task());
      } catch (error) {
        reject(error);
      }
    };
    port2.postMessage(null);
  });
}
