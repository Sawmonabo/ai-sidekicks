import type { DaemonDataEraseResponse } from "@ai-sidekicks/contracts/daemon/data";
import type { LoginAgent } from "#main/operating-system/contract.js";
import type { MainDiagnosticLog } from "../../diagnostic-log.js";
import type { ClientHelperProcess } from "../client/process.js";
import type { DaemonLink } from "../link/status.js";
import type { OfflineBackups } from "./backups.js";
import type { StartedService } from "./start.js";

/** What the supervisor reaches the service through, and where it records what went wrong. */
export interface DaemonSupervisorOptions {
  readonly backups: OfflineBackups;
  readonly loginAgent?: LoginAgent | undefined;
  /** Where the supervisor publishes the service's state and the connected client. */
  readonly link: DaemonLink;
  /** The one client connection, process identity reads and shutdown. */
  readonly helper: Pick<
    ClientHelperProcess,
    | "connect"
    | "closeLink"
    | "dispose"
    | "listen"
    | "call"
    | "subscribe"
    | "readServiceStatus"
    | "wasStopped"
    | "withStoppedService"
    | "whileSignedOut"
    | "endDaemon"
    | "endDaemonProcess"
    | "waitForDaemonErase"
    | "readProcessIdentity"
  >;
  /** Recheck before spawning after a scheduler lookup. External management omits this operation. */
  readonly startService:
    | ((canStart: () => boolean) => Promise<StartedService | undefined>)
    | undefined;
  /** Verify the preceding erase has been acknowledged before sending another. */
  readonly prepareErase: () => Promise<void>;
  /** Reopen for profile cleanup only once the erasing service has exited. */
  readonly finishErase: (
    result: DaemonDataEraseResponse | undefined,
    serviceExit: Promise<void>,
  ) => Promise<void>;
  readonly log: Pick<MainDiagnosticLog, "write">;
}

/** The person's two requests that end the service's work. */
export type ServiceEndingMethod = "daemon.stop" | "daemon.restart";
