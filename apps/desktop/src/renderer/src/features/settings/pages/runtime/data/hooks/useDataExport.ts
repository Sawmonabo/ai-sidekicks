import { useCallback, useSyncExternalStore } from "react";
import type { DataExportProgress } from "@ai-sidekicks/contracts/daemon/data";

import { useKeyBoundValue } from "#renderer/hooks/useKeyBoundValue.js";
import type { Clock } from "#renderer/lib/clock.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { KeyBoundHolder } from "#renderer/lib/key-bound-holder.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useBridgeClock } from "#renderer/services/platform/hooks/useClock.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { DATA_EXPORT_STREAM } from "#shared/daemon/streams.js";
import type { StartedDataExport, Unsubscribe } from "#shared/preload-api.js";

type Job = NonNullable<StartedDataExport>;

interface ExportSnapshot {
  readonly job?: Job;
  readonly progress?: DataExportProgress;
  readonly pending?: "choosing" | "canceling" | "stopping";
  readonly failure?: Refusal;
  readonly retryStanding?: RetryStanding | undefined;
  readonly cancelFailure?: Refusal;
}

interface DataExportControls extends ExportSnapshot {
  readonly isRunning: boolean;
  readonly start: () => void;
  readonly resume: (() => void) | undefined;
  readonly cancel: () => void;
  readonly reveal: () => void;
}

const IDLE: ExportSnapshot = {};

/** A single job and its latest report survive a visit to a different settings page. */
class DataExport {
  readonly #bridge: PlatformBridge;
  readonly #changes = new Emitter<void>("export progress");
  #snapshot: ExportSnapshot = IDLE;
  #close: Unsubscribe | undefined;
  #disposed = false;

  public constructor(bridge: PlatformBridge) {
    this.#bridge = bridge;
  }

  public get snapshot(): ExportSnapshot {
    return this.#snapshot;
  }

  public subscribe(sink: () => void): Unsubscribe {
    return this.#changes.subscribe(sink);
  }

  public async start(clock: Clock): Promise<void> {
    const previous = this.#snapshot;
    if (previous.pending || this.#close || !this.#bridge.native.exportData) return;
    this.#publish({ pending: "choosing" });
    let job: StartedDataExport;
    try {
      job = await this.#bridge.native.exportData();
    } catch (error) {
      this.#publish({ failure: coerceToRefusal(error, DATA_EXPORT_STREAM, "export-failed") });
      return;
    }
    if (this.#disposed) return;
    if (job === null) {
      this.#publish(previous);
      return;
    }
    this.#publish({ job });
    this.#follow(job, clock);
  }

  public resume(clock: Clock): void {
    const { job, retryStanding } = this.#snapshot;
    if (!job || retryStanding !== "spent" || !isRunning(this.#snapshot)) return;
    this.#close?.();
    this.#close = undefined;
    const { failure: _failure, retryStanding: _standing, ...running } = this.#snapshot;
    this.#publish(running);
    this.#follow(job, clock);
  }

  public async cancel(): Promise<void> {
    const { job, pending } = this.#snapshot;
    if (!job || pending || !this.#close) return;
    // Cancel still needs the stream's final answer, even when its retries are spent.
    const { cancelFailure: _failed, ...current } = this.#snapshot;
    this.#publish({ ...current, pending: "canceling" });
    const reply = await callDaemon(this.#bridge, "daemon.dataExport.cancel", { jobId: job.jobId });
    if (this.#snapshot.job !== job || !isRunning(this.#snapshot)) return;
    if (reply.status === "refused") {
      const { pending: _pending, ...running } = this.#snapshot;
      if (reply.refusal.code === "daemon.dataExport.notFound") {
        this.#settle({ failure: reply.refusal });
      } else {
        this.#publish({ ...running, cancelFailure: reply.refusal });
      }
    } else {
      // The job may have completed just before Cancel. Its last report decides.
      this.#publish({ ...this.#snapshot, pending: "stopping" });
    }
  }

  public async reveal(): Promise<void> {
    const { job, progress } = this.#snapshot;
    if (!job || progress?.state !== "completed" || !this.#bridge.native.revealInFileExplorer)
      return;
    this.#publish({ job, progress });
    try {
      await this.#bridge.native.revealInFileExplorer(job.ref);
    } catch (error) {
      if (this.#snapshot.job === job) {
        this.#publish({
          job,
          progress,
          failure: coerceToRefusal(error, "export", "reveal-failed"),
        });
      }
    }
  }

  public dispose(): void {
    this.#disposed = true;
    this.#close?.();
    this.#close = undefined;
    this.#changes.clear();
  }

  #follow(job: Job, clock: Clock): void {
    const retries = new ReadRetries(clock);
    const close = openReopeningSubscription<DataExportProgress>({
      signal: this.#bridge.transportReconnect,
      subject: DATA_EXPORT_STREAM,
      clock,
      retries,
      firstOpenFailure: "refuseAndRetry",
      open: (deliver, onEnded) =>
        this.#bridge.daemon.subscribe(DATA_EXPORT_STREAM, { jobId: job.jobId }, deliver, onEnded),
      onFrame: (progress) => {
        if (progress.state === "running") {
          const { failure: _failed, retryStanding: _standing, ...running } = this.#snapshot;
          this.#publish({ ...running, progress });
        } else if (progress.state === "failed") {
          this.#settle({ failure: refuse(DATA_EXPORT_STREAM, "export-failed", progress.message) });
        } else {
          this.#settle({ job, progress });
        }
      },
      onReopenRefusal: (failure) => {
        if (failure?.code === "daemon.dataExport.notFound") {
          this.#settle({ failure });
        } else if (failure !== undefined) {
          this.#publish({ ...this.#snapshot, failure, retryStanding: retries.standing });
        } else if (this.#snapshot.retryStanding === "spent") {
          this.#publish({ ...this.#snapshot, retryStanding: undefined });
        }
      },
    });
    // A replay can finish before subscribe returns its handle.
    if (isRunning(this.#snapshot)) this.#close = close;
    else close();
  }

  #settle(snapshot: ExportSnapshot): void {
    this.#close?.();
    this.#close = undefined;
    this.#publish(snapshot);
  }

  #publish(snapshot: ExportSnapshot): void {
    this.#snapshot = snapshot;
    this.#changes.emit();
  }
}

const exportsByBridge = new KeyBoundHolder((bridge: PlatformBridge) => new DataExport(bridge));

/** Follow the app's export through completion, cancellation or failure, including after reconnect. */
export function useDataExport(): DataExportControls {
  const bridge = usePlatformBridge();
  const clock = useBridgeClock();
  const resume = useCallback((data: DataExport) => data.resume(clock), [clock]);
  const { subscribe, value, acquire } = useKeyBoundValue(exportsByBridge, bridge, resume);
  const snapshot = useSyncExternalStore(subscribe, () => value?.snapshot ?? IDLE);
  return {
    ...snapshot,
    isRunning: isRunning(snapshot),
    start: () => void acquire().start(clock),
    resume: snapshot.retryStanding === "spent" ? () => acquire().resume(clock) : undefined,
    cancel: () => void acquire().cancel(),
    reveal: () => void acquire().reveal(),
  };
}

function isRunning({ job, progress }: ExportSnapshot): boolean {
  return job !== undefined && (!progress || progress.state === "running");
}
