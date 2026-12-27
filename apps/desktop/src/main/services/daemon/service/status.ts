import type {
  DaemonCannotStart,
  ServiceStatusFile,
} from "@ai-sidekicks/contracts/daemon/service-status";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { LoginAgent } from "#main/operating-system/contract.js";
import type { ServiceCannotStop, WhileSignedOut } from "#shared/daemon/status-topic.js";
import { describeFailure } from "#shared/failure-message.js";
import {
  ClientAddonLoadError,
  ScheduledStartUnknown,
  type ClientHelperProcess,
} from "../client/process.js";

/** Where the supervisor is: running a start, waiting to start again, linked, or done trying. */
export type SupervisorPhase =
  | "idle"
  | "starting"
  | "waiting"
  | "linked"
  | "degraded"
  | "stopped"
  | "quitting"
  | "disposed";

/** Read registration and failure evidence through the same service instance as the link. */
export class ServiceStatus {
  readonly #helper: Pick<ClientHelperProcess, "readServiceStatus" | "whileSignedOut">;
  readonly #logWarning: (message: string) => void;

  readonly #login: LoginAgent | undefined;
  #setting: WhileSignedOut | undefined;

  public constructor(
    helper: Pick<ClientHelperProcess, "readServiceStatus" | "whileSignedOut">,
    logWarning: (message: string) => void,
    login?: LoginAgent,
  ) {
    this.#login = login;
    this.#helper = helper;
    this.#logWarning = logWarning;
  }

  public get whileSignedOut(): WhileSignedOut | undefined {
    return this.#login?.whileSignedOut ?? this.#setting;
  }

  public loginRefusal(): DaemonCannotStart | undefined {
    return this.#login?.denied ? { reason: "turnedOffInLoginItems" } : undefined;
  }

  /** Observe the login pane on activation only. A later Stop still blocks a new start. */
  public watchLogin(
    current: () => boolean,
    canStart: () => boolean,
    changed: () => void,
  ): (() => void) | undefined {
    const login = this.#login;
    return login?.onActive(() => {
      if (!current()) return;
      void login
        .observe(() => current() && canStart())
        .then(
          () => {
            if (current()) changed();
          },
          (failure: unknown) =>
            this.#logWarning("Could not read Login Items. " + describeFailure(failure)),
        );
    });
  }

  public async readSetting(): Promise<void> {
    if (this.#login) return;
    try {
      this.#setting = await this.#helper.whileSignedOut();
    } catch (failure) {
      this.#logWarning(`Could not read the signed-out setting. ${describeFailure(failure)}`);
      this.#setting = undefined;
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
    return status !== undefined && "cannotStart" in status
      ? status.cannotStart
      : this.loginRefusal();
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
