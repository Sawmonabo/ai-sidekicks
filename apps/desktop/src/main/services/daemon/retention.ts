import {
  DEFAULT_KEEP_DIAGNOSTIC_LOGS_DAYS,
  DEFAULT_KEEP_DIAGNOSTIC_LOGS_MS,
} from "@ai-sidekicks/contracts/daemon/retention";

import { RETENTION_STREAM } from "#shared/daemon/streams.js";
import { describeSubscriptionEnd } from "#shared/daemon/forwarding.js";
import type { MainDiagnosticLog } from "../diagnostic-log.js";
import type { DaemonLink } from "./link/status.js";
import type { MainDaemonClient } from "./client/process.js";

const DAY_MS = DEFAULT_KEEP_DIAGNOSTIC_LOGS_MS / DEFAULT_KEEP_DIAGNOSTIC_LOGS_DAYS;

/** Keep main's log on the same period as the service even when no settings page is open. */
export function followLogRetention(link: DaemonLink, log: MainDiagnosticLog): () => void {
  let current: MainDaemonClient | undefined;
  let close: (() => void) | undefined;
  let hasPeriod = false;
  function applyPeriod(keepMs: number): void {
    hasPeriod = true;
    log.dropPastKeeping(keepMs);
  }
  const unsubscribe = link.subscribe(({ connection }) => {
    if (!hasPeriod && (connection.kind === "degraded" || connection.kind === "stopped")) {
      applyPeriod(DEFAULT_KEEP_DIAGNOSTIC_LOGS_MS);
    }
    if (link.client === current) return;
    close?.();
    current = link.client;
    close = current?.subscribe(
      RETENTION_STREAM,
      {},
      ({ keepDiagnosticLogsDays }) => applyPeriod(keepDiagnosticLogsDays * DAY_MS),
      (end) => {
        if (!hasPeriod) applyPeriod(DEFAULT_KEEP_DIAGNOSTIC_LOGS_MS);
        log.write({
          level: "warning",
          source: "main/services/daemon",
          message: `Log retention updates ended: ${describeSubscriptionEnd(end)}`,
        });
      },
    );
  });
  return () => {
    unsubscribe();
    close?.();
  };
}
