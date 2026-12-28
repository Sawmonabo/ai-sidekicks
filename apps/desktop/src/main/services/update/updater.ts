// The profile's single owner checks and stages one bundled release. A command,
// a press in General and the timer all reach the same electron-updater instance.
import { lstat } from "node:fs/promises";
import path from "node:path";
import { app } from "electron";
import type { AppUpdater, UpdateDownloadedEvent } from "electron-updater";
import type { AppUpdateReply } from "@ai-sidekicks/contracts/release-manifest";
import type { UpdateFailedStep, UpdateSelfBlock, UpdateState } from "#shared/preload-api.js";
import { describeFailure } from "#shared/failure-message.js";
import {
  PendingRelaunch,
  type MainOperatingSystem,
  type ReadInstallerUpdate,
} from "../../operating-system/contract.js";
import { checkDownload } from "../../operating-system/update/artifact.js";
import type { MainDiagnosticLog } from "../diagnostic-log.js";
import { isMissingPath } from "../missing-path.js";
import { installRelease, type DesktopInstall } from "./install.js";
import { finishInstall } from "./recovery.js";
import {
  isVerificationFailure,
  offeredRelease,
  readRecord,
  saveRecord,
  UnverifiedRelease,
  type Release,
  type UpdateRecord,
} from "./release.js";

const CHECK_EVERY_MS = 4 * 60 * 60 * 1000;
const NO_UPDATER = { kind: "noUpdater" } as const;
const SOURCE = "main/update";

/** The app's own release feed and the single flight allowed to change its selected asset. */
export class AppUpdates {
  readonly #options: UpdateOptions;
  readonly #userData = app.getPath("userData");
  #record: UpdateRecord | undefined;
  #recovering = false;
  #interrupted: PendingRelaunch | undefined;
  #stopRecoveryWatch: (() => void) | undefined;
  #pending: string | undefined;
  #state: UpdateState = { status: "idle" };
  #blocked: UpdateSelfBlock | undefined;
  #feed: AppUpdater | undefined;
  #selected: Release | undefined;
  #staged: { release: Release; event: UpdateDownloadedEvent; check: () => void } | undefined;
  #automatic: ReturnType<typeof setInterval> | undefined;
  #desktop: DesktopInstall | undefined;
  #restart: AbortController | undefined;
  #active: { request: Request; answer: Promise<AppUpdateReply> } | undefined;

  private constructor(options: UpdateOptions) {
    this.#options = options;
  }

  /** Open only the installed distribution's updater. Local builds keep their unavailable state. */
  public static async open(
    options: UpdateOptions,
    readInstaller: ReadInstallerUpdate | undefined,
  ): Promise<AppUpdates> {
    const updates = new AppUpdates(options);
    if (!app.isPackaged || app.commandLine.hasSwitch("user-data-dir")) {
      updates.#unavailable();
      return updates;
    }
    // A missing helper or unreadable package marker blocks new downloads. Neither
    // can settle a replacement whose service still needs to prove it can start.
    try {
      updates.#blocked = await options.system.updateBlock?.(readInstaller);
    } catch (failure) {
      options.log.write({ level: "error", source: SOURCE, message: describeFailure(failure) });
      updates.#blocked = NO_UPDATER;
    }
    try {
      const destination = await options.system.installRecovery.destination();
      if (destination !== undefined) {
        const version = app.getVersion();
        updates.#record = await readRecord(updates.#userData, version, options.system, destination);
        updates.#pending = updates.#record?.staged?.version;
        const install = updates.#record?.install;
        updates.#recovering =
          install !== undefined && (install.from !== version || install.phase !== "rolledBack");
      }
      if (destination !== undefined && !updates.#blocked && (await hasPackagedFeed())) {
        // CJS exposes autoUpdater through a lazy getter on its default export.
        const { default: library } = await import("electron-updater");
        const feed = library.autoUpdater;
        feed.autoDownload = false;
        feed.autoInstallOnAppQuit = false;
        feed.allowDowngrade = false;
        feed.disableWebInstaller = true;
        feed.logger = null;
        feed.on("download-progress", ({ percent }) => updates.#progress(percent));
        updates.#feed = feed;
        if (updates.#record && !updates.#recovering) {
          if (updates.#record.install)
            updates.#show({ status: "rolledBack", version: updates.#record.latest.version });
          else updates.#offer(updates.#record.latest);
        }
      }
    } catch (failure) {
      options.log.write({ level: "error", source: SOURCE, message: describeFailure(failure) });
      updates.#feed = undefined;
    }
    if (!updates.#feed) updates.#unavailable();
    return updates;
  }

  /** The same snapshot sent to every open Settings page. */
  public get state(): UpdateState {
    return this.#state;
  }

  /** A change to the preference either starts one schedule or removes it. */
  public setAutomatic(enabled: boolean): void {
    if (!enabled || !this.#feed) {
      clearInterval(this.#automatic);
      this.#automatic = undefined;
    } else if (this.#automatic === undefined) {
      const check = (): void => {
        if (!this.#active && this.#state.status !== "ready") void this.request("check");
      };
      this.#automatic = setInterval(check, CHECK_EVERY_MS);
      this.#automatic.unref();
      if (this.#state.status !== "rolledBack") check();
    }
  }

  /** A running desktop can perform the quit work and supervise the selected service. */
  public attach(desktop: DesktopInstall): void {
    this.#desktop = desktop;
    if (this.#record && this.#recovering) {
      desktop.supervisor.requireReadyRelease(app.getVersion());
      void this.#finishInstall(this.#record, desktop);
    }
  }

  /** An inspection uses no download, record write or change of the screen. */
  public request(request: Request): Promise<AppUpdateReply> {
    if (this.#recovering || this.#interrupted) return Promise.resolve({ kind: "failed" });
    if (this.#restart) {
      const version = this.#record?.staged?.version;
      return Promise.resolve(
        request === "inspect" && version ? { kind: "available", version } : { kind: "failed" },
      );
    }
    const requested = request === "download" ? this.#record?.latest : undefined;
    if (request === "download" && !requested) return this.#run("check");
    return this.#run(request, requested);
  }

  /** Rebind a previous launch's cached download through the same updater before stopping work. */
  public async restart(): Promise<void> {
    if (this.#restart) return;
    const desktop = this.#desktop;
    const feed = this.#feed;
    const record = this.#record;
    const release = record?.latest;
    if (this.#recovering) {
      if (record && desktop && this.#state.status === "error") {
        await this.#finishInstall(record, desktop, true);
      }
      return;
    }
    if (this.#state.status === "error" && this.#state.step === "restart" && !record?.staged) {
      await this.request("check");
      return;
    }
    if (
      !desktop ||
      !feed ||
      !release ||
      !record ||
      record.staged?.version !== release.version ||
      (this.#state.status !== "ready" &&
        !(this.#state.status === "error" && this.#state.step === "restart"))
    ) {
      throw new Error("There is no staged update to install.");
    }
    const controller = new AbortController();
    this.#restart = controller;
    try {
      if (this.#staged?.release !== release) {
        const answer = await this.#run("download", release);
        if (answer.kind !== "ready" || answer.version !== release.version) return;
      }
      const staged = this.#record;
      const download = this.#staged;
      if (
        staged?.latest !== release ||
        staged.staged?.version !== release.version ||
        download?.release !== release ||
        download.event.downloadedFile !== staged.staged.cacheFile
      )
        throw new Error("The staged update changed.");
      if (!this.#interrupted) download.check();
      const installed = await desktop.supervisor.restartWhenIdle({
        signal: controller.signal,
        onFrame: (frame) => {
          this.#show(
            frame.kind === "waiting"
              ? { status: "waiting", waitingOn: frame.waitingOn }
              : { status: "restarting" },
          );
        },
        saveWindows: desktop.saveWindows,
        install: () => {
          if (!this.#interrupted) download.check();
          return installRelease(
            feed,
            desktop,
            this.#options.system,
            staged,
            download.event,
            this.#interrupted,
          );
        },
      });
      if (!installed) this.#offer(release);
    } catch (failure) {
      if (failure instanceof PendingRelaunch) this.#interrupted = failure;
      await this.#failed("restart", failure);
    } finally {
      this.#restart = undefined;
    }
  }

  /** Closing the subscription after admission has closed cannot cancel the install. */
  public cancelRestart(): void {
    if (this.#state.status !== "restarting") this.#restart?.abort();
  }

  async #finishInstall(
    record: UpdateRecord,
    desktop: DesktopInstall,
    retry = false,
  ): Promise<void> {
    this.#stopRecoveryWatch?.();
    this.#stopRecoveryWatch = undefined;
    try {
      const restoring = (): void => this.#show({ status: "restarting", recovering: true });
      const interrupted = this.#interrupted;
      if (interrupted) {
        restoring();
        await desktop.supervisor.rollbackInstall(interrupted.prepare);
        app.exit(0);
        return;
      }
      this.#show({ status: "restarting" });
      if (retry) desktop.supervisor.requestStart();
      this.#record = await finishInstall(record, desktop, this.#options.system, retry, restoring);
      this.#recovering = false;
      if (!this.#feed) {
        this.#unavailable();
      } else if (this.#record?.install?.phase === "rolledBack") {
        this.#show({ status: "rolledBack", version: record.latest.version });
      } else if (this.#record) {
        this.#show({ status: "error", step: "restart" });
      } else {
        this.#show({ status: "idle" });
        if (this.#automatic) void this.request("check");
      }
    } catch (failure) {
      this.#options.log.write({
        level: "error",
        source: SOURCE,
        message: describeFailure(failure),
      });
      if (failure instanceof PendingRelaunch) this.#interrupted = failure;
      this.#show({ status: "error", step: "restart", recovering: true });
      // A service may also return through a separate manual start. Never use
      // the running desktop's link to settle an image already swapped on disk.
      if (!this.#interrupted && desktop.link.state.connection.kind !== "connected") {
        this.#stopRecoveryWatch = desktop.link.subscribe(({ connection }) => {
          if (connection.kind === "connected") void this.#finishInstall(record, desktop);
        });
      }
    }
  }

  #run(request: Request, requested?: Release): Promise<AppUpdateReply> {
    const active = this.#active;
    if (active) {
      if (active.request === request || (request === "inspect" && active.request !== "download"))
        return active.answer;
      const owner = this.#restart;
      return active.answer.then(() =>
        owner === this.#restart ? this.#run(request, requested) : { kind: "failed" as const },
      );
    }
    const answer = this.#perform(request, requested).finally(() => {
      this.#active = undefined;
    });
    this.#active = { request, answer };
    return answer;
  }

  async #perform(request: Request, requested?: Release): Promise<AppUpdateReply> {
    const feed = this.#feed;
    if (!feed) return { kind: "failed" };
    let step: UpdateFailedStep = "check";
    try {
      const isInspection = request === "inspect";
      let release = requested && requested === this.#selected ? requested : undefined;
      if (!release) {
        if (!isInspection) this.#show({ status: "checking" });
        // A check can change electron-updater's private download target even when
        // the command only asked to inspect it. Re-bind on the next press.
        this.#selected = undefined;
        const result = await feed.checkForUpdates();
        if (result === null) throw new Error("The installed update feed was unavailable.");
        if (!result.isUpdateAvailable) {
          if (this.#record) throw new UnverifiedRelease("The last release is no longer offered.");
          if (!isInspection)
            this.#show({ status: "idle", lastCheckedAt: new Date().toISOString() });
          return { kind: "current" };
        }
        release = offeredRelease(result.updateInfo, this.#record?.latest);
        if (release === this.#record?.latest && this.#record.install?.phase === "rolledBack") {
          if (!isInspection) this.#show({ status: "rolledBack", version: release.version });
          return { kind: "current" };
        }
        if (isInspection) return { kind: "available", version: release.version };
        if (release !== this.#record?.latest) {
          const next = { staged: this.#record?.staged, latest: release };
          await saveRecord(this.#userData, next, this.#options.system);
          this.#record = next;
        }
        this.#selected = release;
      }
      step = "download";
      if (request === "check" || (requested && requested !== release)) {
        this.#offer(release);
        return { kind: "available", version: release.version };
      }
      if (release !== this.#staged?.release) {
        await this.#stage(feed, release);
      }
      this.#offer(release);
      return { kind: "ready", version: release.version };
    } catch (failure) {
      await this.#failed(request === "inspect" ? "inspect" : step, failure);
      return { kind: "failed" };
    }
  }

  async #failed(step: UpdateFailedStep | "inspect", failure: unknown): Promise<void> {
    let message = describeFailure(failure);
    if (
      (step === "download" || step === "restart") &&
      !this.#interrupted &&
      isVerificationFailure(failure)
    ) {
      step = "verify";
      // Retry must reselect the release and receive a new download event. Keep
      // the monotone release identity but never advertise rejected bytes.
      this.#selected = undefined;
      this.#staged = undefined;
      const record = this.#record;
      if (record && record.staged?.version === record.latest.version) {
        this.#pending = undefined;
        this.#record = { latest: record.latest };
        try {
          await saveRecord(this.#userData, this.#record, this.#options.system);
        } catch (error) {
          message += " Could not clear the staged update. " + describeFailure(error);
        }
      }
    }
    this.#options.log.write({ level: "error", source: SOURCE, message });
    if (step !== "inspect") this.#show({ status: "error", step });
  }

  async #stage(feed: AppUpdater, release: Release): Promise<void> {
    this.#show(
      {
        status: "downloading",
        percent: 0,
        version: release.version,
        releasedAt: release.releasedAt,
      },
      release,
    );
    let download: UpdateDownloadedEvent | undefined;
    const downloaded = (event: UpdateDownloadedEvent): void => {
      if (event.version === release.version) download = event;
    };
    feed.once("update-downloaded", downloaded);
    try {
      await feed.downloadUpdate();
    } finally {
      feed.removeListener("update-downloaded", downloaded);
    }
    if (!download?.downloadedFile)
      throw new UnverifiedRelease("The updater did not confirm the download.");
    const cacheFile = download.downloadedFile;
    this.#show({ status: "verifying" }, release);
    offeredRelease(download, release);
    const check = await checkDownload(download);
    check();
    const record = { latest: release, staged: { version: release.version, cacheFile } };
    await saveRecord(this.#userData, record, this.#options.system);
    this.#record = record;
    // Rebinding the same cached release still leaves the previous run's
    // download unapplied through waiting, cancellation and an ordinary failure.
    if (this.#pending !== release.version) this.#pending = undefined;
    this.#staged = { release, event: download, check };
  }

  #progress(percent: number): void {
    if (this.#state.status !== "downloading" || !Number.isFinite(percent)) return;
    const next = Math.max(0, Math.min(100, Math.floor(percent)));
    if (next === 100) this.#show({ status: "verifying" }, this.#selected);
    else if (next !== this.#state.percent) this.#show({ ...this.#state, percent: next });
  }

  #offer(release: Release): void {
    if (!this.#interrupted && this.#staged?.release === release) this.#staged.check();
    const { version, releasedAt } = release;
    this.#show(
      this.#record?.staged?.version === version
        ? { status: "ready", version }
        : { status: "available", version, releasedAt },
      release,
    );
  }

  #unavailable(): void {
    // Update eligibility does not invalidate a completed recovery for this installation.
    const record = this.#record;
    this.#show({
      status: "unavailable",
      cannotUpdateItself: this.#blocked ?? NO_UPDATER,
      ...(!this.#recovering &&
        record?.install?.phase === "rolledBack" && {
          rolledBackVersion: record.latest.version,
        }),
    });
  }

  #show(state: UpdateState, release?: Release): void {
    const staged = this.#pending;
    this.#state = {
      ...state,
      ...(release && { version: release.version }),
      ...(release?.notes && { notes: release.notes }),
      ...(staged && { staged: { version: staged } }),
    };
    this.#options.publish(this.#state);
  }
}

async function hasPackagedFeed(): Promise<boolean> {
  // Only use the config supplied by the distribution. No inherited URL or
  // developer fallback is allowed to select a feed for an installation.
  try {
    const config = await lstat(path.join(process.resourcesPath, "app-update.yml"));
    return config.isFile();
  } catch (error) {
    if (isMissingPath(error)) return false;
    throw error;
  }
}

interface UpdateOptions {
  readonly system: MainOperatingSystem;
  readonly log: Pick<MainDiagnosticLog, "write">;
  readonly publish: (state: UpdateState) => void;
}

type Request = "check" | "inspect" | "stage" | "download";
