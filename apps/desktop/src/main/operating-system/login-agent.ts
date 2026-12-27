// The signed desktop registers its own bundle. The helper holds the same account
// as the command line while main talks to Electron's Service Management API.
import { stat } from "node:fs/promises";
import path from "node:path";
import { app, systemPreferences } from "electron";
import { DAEMON_LAUNCHD_LABEL } from "@ai-sidekicks/contracts/app-identity";
import { DAEMON_LOGIN_ITEMS_DISABLED } from "@ai-sidekicks/contracts/daemon/status";
import type { LoginAgentState } from "../services/daemon/client/messages.js";
import type { ClientHelperProcess } from "../services/daemon/client/process.js";
import type { StartedService } from "../services/daemon/service/start.js";
import type { LoginAgent } from "./contract.js";

const SERVICE = { type: "agentService", serviceName: DAEMON_LAUNCHD_LABEL + ".plist" } as const;
const REGISTERED_BUILD = DAEMON_LAUNCHD_LABEL + ".registeredBuild";

type LoginOperation = "observe" | "recheck" | "start";

/** Serialize starts and observations, including a return from System Settings during startup. */
export class MacLoginAgent implements LoginAgent {
  readonly #helper: Pick<ClientHelperProcess, "loginAgent" | "wasStopped">;
  readonly #program: string;
  readonly #openForPerson: () => boolean;
  readonly #startSession: () => Promise<StartedService>;
  #serial: Promise<void> = Promise.resolve();
  #setting: NonNullable<LoginAgentState["whileSignedOut"]> | undefined;
  #sessionRequested = false;
  #denied = false;
  #takeoverPending = false;

  public constructor(
    helper: Pick<ClientHelperProcess, "loginAgent" | "wasStopped">,
    program: string,
    openForPerson: () => boolean,
    startSession: () => Promise<StartedService>,
  ) {
    this.#helper = helper;
    this.#program = program;
    this.#openForPerson = openForPerson;
    this.#startSession = startSession;
  }

  public get whileSignedOut(): NonNullable<LoginAgentState["whileSignedOut"]> | undefined {
    return this.#setting;
  }

  public get denied(): boolean {
    return this.#denied;
  }

  public get takeoverPending(): boolean {
    return this.#takeoverPending;
  }

  public onActive(refresh: () => void): () => void {
    app.on("did-become-active", refresh);
    return () => {
      app.off("did-become-active", refresh);
    };
  }

  public async recheckTakeover(canStart: () => boolean): Promise<void> {
    await this.#schedule("recheck", canStart);
  }

  public async observe(canStart: () => boolean): Promise<void> {
    await this.#schedule("observe", canStart);
  }

  public start(canStart: () => boolean): Promise<StartedService | undefined> {
    return this.#schedule("start", canStart);
  }

  #schedule(
    operation: LoginOperation,
    canStart: () => boolean,
  ): Promise<StartedService | undefined> {
    const next = this.#serial.then(() => this.#apply(operation, canStart));
    this.#serial = next.then(
      () => undefined,
      () => undefined,
    );
    return next;
  }

  async #apply(
    operation: LoginOperation,
    canStart: () => boolean,
  ): Promise<StartedService | undefined> {
    if (operation === "recheck" && !this.#takeoverPending) return;
    const start = operation === "start";
    const session = start && this.#sessionRequested;
    if (operation !== "recheck") this.#sessionRequested = false;
    const inspect = operation === "observe" || session;
    const state = await this.#helper.loginAgent(inspect ? "inspect" : "prepare");
    if (!state?.commandLine) this.#takeoverPending = false;
    if (!state) return;
    try {
      // A system service or another registration may have replaced the agent
      // while the link was down. Never carry its pending restart to that owner.
      if (operation === "recheck") {
        this.#takeoverPending =
          state.commandLine && state.running && !state.disabled && (await this.#mayStart(canStart));
        return;
      }
      const previous = this.#setting;
      if (state.whileSignedOut !== null) this.#setting = state.whileSignedOut;
      else if (previous === "on" || previous === "turnedOffInLoginItems") this.#setting = "off";
      const installed =
        state.whileSignedOut === "on" || state.whileSignedOut === "turnedOffInLoginItems";
      if (installed) {
        this.#takeoverPending = false;
        const current = status();
        if (current === "enabled" || current === "requires-approval") unregister();
        await this.#consent(false);
        this.#sessionRequested =
          !start &&
          !state.running &&
          state.whileSignedOut === "turnedOffInLoginItems" &&
          this.#openForPerson() &&
          !app.getLoginItemSettings().wasOpenedAtLogin;
        // System services require root to kickstart. Never replace an enabled one.
        // When turned off, an ordinary app launch may run a local session only.
        if (
          session &&
          !state.running &&
          this.#openForPerson() &&
          state.whileSignedOut === "turnedOffInLoginItems" &&
          (await this.#mayStart(canStart))
        ) {
          return await this.#startSession();
        }
        return;
      }
      if (state.disabled || status() === "requires-approval") {
        await this.#consent(true);
        if (start) throw new Error(DAEMON_LOGIN_ITEMS_DISABLED);
        return;
      }
      await this.#consent(false);
      const removed = previous === "on" || previous === "turnedOffInLoginItems";
      if (!start && !state.commandLine && !removed) return;
      if (!this.#openForPerson() || !(await this.#mayStart(canStart))) return;
      // A lost socket alone does not prove that unregistering is safe.
      if (state.running && !state.commandLine) return;
      const build = await buildIdentity(this.#program);
      if (!(await this.#mayStart(canStart))) return;
      if (state.commandLine) {
        const next = status();
        if (next === "not-found") throw new Error("The app’s login agent is missing.");
        if (next === "requires-approval") return await this.#refuse();
        // Bootout stops the service. Leave a live agent to the supervisor's
        // idle restart, then select the registration again on the next start.
        this.#takeoverPending = true;
        if (state.running) return;
        await this.#helper.loginAgent("retire");
        this.#takeoverPending = false;
        if (!(await this.#mayStart(canStart))) return;
      }
      let current = status();
      if (
        current === "enabled" &&
        (!state.loaded ||
          state.commandLine ||
          systemPreferences.getUserDefault(REGISTERED_BUILD, "string") !== build)
      ) {
        unregister();
        current = status();
      }
      if (current === "not-registered") {
        app.setLoginItemSettings({ ...SERVICE, openAtLogin: true });
        current = status();
      }
      if (current === "requires-approval") return await this.#refuse();
      if (current !== "enabled") throw new Error("Could not register the app’s login agent.");
      systemPreferences.setUserDefault(REGISTERED_BUILD, "string", build);
      if (start && (await this.#mayStart(canStart))) {
        const consent = status();
        if (consent === "requires-approval") return await this.#refuse();
        if (consent === "enabled") await this.#helper.loginAgent("start");
      }
    } finally {
      await this.#helper.loginAgent("release");
    }
  }

  async #refuse(): Promise<never> {
    await this.#consent(true);
    throw new Error(DAEMON_LOGIN_ITEMS_DISABLED);
  }

  async #consent(denied: boolean): Promise<void> {
    if (denied) this.#takeoverPending = false;
    this.#denied = denied;
    await this.#helper.loginAgent(denied ? "denied" : "allowed");
  }

  async #mayStart(canStart: () => boolean): Promise<boolean> {
    return canStart() && !(await this.#helper.wasStopped()) && canStart();
  }
}

/** Read the item again after every change. Electron's setter has no success result. */
function status() {
  return app.getLoginItemSettings(SERVICE).status;
}

function unregister(): void {
  app.setLoginItemSettings({ ...SERVICE, openAtLogin: false });
  if (status() !== "not-registered") {
    throw new Error("Could not remove the app’s login agent.");
  }
  systemPreferences.removeUserDefault(REGISTERED_BUILD);
}

/** Remember the actual program and property list across relaunches, including reinstalls. */
async function buildIdentity(program: string): Promise<string> {
  const list = path.join(process.resourcesPath, "../Library/LaunchAgents", SERVICE.serviceName);
  const parts = await Promise.all(
    [program, list].map(async (file) => {
      const info = await stat(file, { bigint: true });
      if (!info.isFile()) throw new Error("The background service installation is incomplete.");
      return [info.dev, info.ino, info.size, info.mtimeNs].join("/");
    }),
  );
  return [app.getVersion(), ...parts].join(":");
}
