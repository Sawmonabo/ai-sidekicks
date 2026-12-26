import type {
  DaemonCannotStart,
  ServiceStatusFile,
} from "@ai-sidekicks/contracts/daemon/service-status";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { ServiceCannotStop, WhileSignedOut } from "#shared/daemon/status-topic.js";
import { describeFailure } from "#shared/failure-message.js";
import {
  ClientAddonLoadError,
  ScheduledStartUnknown,
  type ClientHelperProcess,
} from "../client/process.js";

/** Read registration and failure evidence through the same service instance as the link. */
export class ServiceStatus {
  readonly #helper: Pick<ClientHelperProcess, "readServiceStatus" | "whileSignedOut">;
  readonly #logWarning: (message: string) => void;

  public constructor(
    helper: Pick<ClientHelperProcess, "readServiceStatus" | "whileSignedOut">,
    logWarning: (message: string) => void,
  ) {
    this.#helper = helper;
    this.#logWarning = logWarning;
  }

  public async whileSignedOut(): Promise<WhileSignedOut | undefined> {
    try {
      return await this.#helper.whileSignedOut();
    } catch (failure) {
      this.#logWarning(`Could not read the signed-out setting. ${describeFailure(failure)}`);
      return undefined;
    }
  }

  public async cannotStop(
    endingError: JsonRpcError | undefined,
  ): Promise<ServiceCannotStop | undefined> {
    const status = await this.#readStatusFile();
    if (status !== undefined && "cannotStop" in status) return status.cannotStop;
    if (endingError === undefined) return undefined;
    return status !== undefined && "stopping" in status
      ? { reason: "stillStopping", step: status.stopping.step }
      : { reason: "notEnded", error: endingError.message };
  }

  /** Consult saved status only for an absent listener, a failed launch or a child exit. */
  public async cannotStart(launchFailure?: unknown): Promise<DaemonCannotStart | undefined> {
    if (
      launchFailure instanceof ClientAddonLoadError ||
      launchFailure instanceof ScheduledStartUnknown
    )
      return;
    const status = await this.#readStatusFile();
    return status !== undefined && "cannotStart" in status ? status.cannotStart : undefined;
  }

  async #readStatusFile(): Promise<ServiceStatusFile | undefined> {
    try {
      return await this.#helper.readServiceStatus();
    } catch (failure) {
      this.#logWarning(
        `The background service's status file could not be read: ${describeFailure(failure)}`,
      );
      return undefined;
    }
  }
}
