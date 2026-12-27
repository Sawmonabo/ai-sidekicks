// Every bridge member's channels are answered, and refuse a frame that is not one of the app's own
// documents; a page's port to the client helper reaches the helper only from one of them. A system
// failure reaches the page as the channel's own sentence, with no path, channel or code in it, and
// main's log keeps it whole; a failure main wrote crosses as it is.

import { mkdtemp, rm, stat, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";

import { afterEach, beforeEach, describe, expect, it, vi, type Mock } from "vitest";

import {
  BRIDGE_CHANNELS,
  BRIDGE_MEMBER_CHANNELS,
  OPEN_DAEMON_PORT_CHANNEL,
  OPEN_DAEMON_SUBSCRIPTION_CHANNEL,
} from "#shared/bridge-channels.js";
import { DEFAULT_APPEARANCE_RECORD } from "#shared/appearance.js";
import { createElectronMock } from "#test/helpers/electron/mock/module.js";
import { INDEX_URL } from "#test/helpers/electron/mock/readers.js";
import type { MainDiagnosticLog } from "../services/diagnostic-log.js";

const electronMock = createElectronMock();

vi.mock("electron", () => electronMock.moduleExports);

let userData: string;
/** The pasted pictures' folder under `userData`. */
let pastedImagesFolder: string;
let log: { readonly write: Mock<MainDiagnosticLog["write"]> };
let adoptWindowPort: Mock;

beforeEach(async () => {
  electronMock.reset();
  userData = await mkdtemp(path.join(tmpdir(), "sidekicks-bridge-handlers-test-"));
  vi.resetModules();
  const { createClipboardCopies, installBridgeHandlers } = await import("./install-handlers.js");
  const { DaemonLink } = await import("../services/daemon/link/status.js");
  const { FilePathRefs } = await import("./file-path/refs.js");
  const { PASTED_IMAGES_FOLDER_NAME, PastedImages } = await import("./native/file-intake.js");
  const { selectMainOperatingSystem } = await import("../operating-system/selection.js");
  const link = new DaemonLink();
  log = { write: vi.fn<MainDiagnosticLog["write"]>() };
  const filePathRefs = new FilePathRefs();
  pastedImagesFolder = path.join(userData, PASTED_IMAGES_FOLDER_NAME);
  const pastedImages = new PastedImages({
    folder: pastedImagesFolder,
    filePathRefs,
    log,
  });
  adoptWindowPort = vi.fn();
  const operatingSystem = selectMainOperatingSystem(process.platform);
  installBridgeHandlers({
    clipboardCopies: createClipboardCopies(operatingSystem),
    browser: { publishPaneRect: vi.fn(), act: vi.fn() },
    userData,
    filePathRefs,
    pastedImages,
    supervisor: {
      requestStart: vi.fn(),
      endService: vi.fn(),
      readBackups: vi.fn(),
      requestRestore: vi.fn(),
      requestErase: vi.fn(),
    },
    helperProcess: { adoptWindowPort, readPageSave: vi.fn() },
    daemonLink: link,
    updates: {
      state: { status: "unavailable", cannotUpdateItself: { kind: "noUpdater" } },
      request: vi.fn(),
      restart: vi.fn(),
      cancelRestart: vi.fn(),
    },
    log,
    appDiagnosticRelay: { reportFromWindow: vi.fn() },
    windowContext: {
      appearance: {
        choose: vi.fn(),
        painted: { record: DEFAULT_APPEARANCE_RECORD, schemeSaveFailure: null },
      },
      openWindows: {
        windowWithId: vi.fn(),
        documentOfWindow: vi.fn(),
        isConsoleDocument: vi.fn(),
        windowUsedLast: vi.fn(),
        setDefaultSizes: vi.fn(),
        endSafeStart: vi.fn(),
        readNavigationRequest: vi.fn(),
        windowActions: { setReady: vi.fn() },
      },
    },
    // The host's own module, as the handlers write to this machine's disk.
    operatingSystem,
  });
});

afterEach(async () => {
  await rm(userData, { recursive: true, force: true });
});

/** Call a registered channel as a frame at `frameUrl` would. */
function invokeFrom(frameUrl: string | undefined, channel: string, request?: unknown): unknown {
  const handler = electronMock.ipcHandlers.get(channel) as
    | ((event: unknown, request: unknown) => unknown)
    | undefined;
  if (handler === undefined) {
    throw new Error(`nothing answers ${channel}`);
  }
  return handler(
    { senderFrame: frameUrl === undefined ? null : { url: frameUrl }, sender: {} },
    request,
  );
}

describe("the bridge's channels", () => {
  it("answers every member's channels, refusing an outside origin and a frame with no document", async () => {
    const invokedChannels = new Set(
      Object.values(BRIDGE_MEMBER_CHANNELS)
        .flat()
        .filter(
          (channel) =>
            channel !== OPEN_DAEMON_SUBSCRIPTION_CHANNEL && channel !== OPEN_DAEMON_PORT_CHANNEL,
        ),
    );
    for (const channel of invokedChannels) {
      await expect(invokeFrom("https://example.com/", channel)).rejects.toThrow(
        `${channel} answers only the app's own renderer documents.`,
      );
      await expect(invokeFrom(undefined, channel)).rejects.toThrow(
        `${channel} answers only the app's own renderer documents.`,
      );
    }
    // The synchronous channel answers a refusal instead of throwing, so the page never waits.
    const channel = OPEN_DAEMON_SUBSCRIPTION_CHANNEL;
    const openSubscription = electronMock.ipcListeners.get(channel);
    if (openSubscription === undefined) {
      throw new Error(`nothing answers ${channel}`);
    }
    for (const frameUrl of ["https://example.com/", undefined]) {
      const event = {
        senderFrame: frameUrl === undefined ? null : { url: frameUrl },
        sender: {},
        returnValue: undefined,
      };
      openSubscription(event as never);
      expect(event.returnValue).toStrictEqual({
        outcome: "failed",
        message: `${channel} answers only the app's own renderer documents.`,
      });
    }
  });

  it("hands an app document's port to the client helper, and closes one from another origin", () => {
    const openPort = electronMock.ipcListeners.get(OPEN_DAEMON_PORT_CHANNEL);
    if (openPort === undefined) {
      throw new Error(`nothing answers ${OPEN_DAEMON_PORT_CHANNEL}`);
    }
    const portFrom = (frameUrl: string) => {
      const port = { close: vi.fn() };
      const sender = { id: 1 };
      openPort({ senderFrame: { url: frameUrl }, sender, ports: [port] } as never);
      return { port, sender };
    };

    const foreign = portFrom("https://example.com/");
    expect(foreign.port.close).toHaveBeenCalledTimes(1);
    expect(adoptWindowPort).not.toHaveBeenCalled();

    const own = portFrom(INDEX_URL);
    expect(own.port.close).not.toHaveBeenCalled();
    expect(adoptWindowPort).toHaveBeenCalledWith(own.sender, own.port);
  });

  it("negative control: answers the app's own document", async () => {
    await expect(invokeFrom(INDEX_URL, BRIDGE_CHANNELS.readUpdateState)).resolves.toStrictEqual({
      status: "unavailable",
      cannotUpdateItself: { kind: "noUpdater" },
    });
    await expect(invokeFrom(INDEX_URL, BRIDGE_CHANNELS.readKeyboardMap)).resolves.toStrictEqual({
      map: {},
    });
  });

  it("answers a system failure by one fixed message naming nothing, and logs it whole", async () => {
    // The `PastedImages` constructor makes its folder under the profile; once it is made, nothing
    // makes the profile folder again behind the file that replaces it.
    await vi.waitFor(() => stat(pastedImagesFolder));
    // The profile folder is a file, so writing the map under it fails in the operating system.
    await rm(userData, { recursive: true, force: true });
    await writeFile(userData, "");

    const writing = invokeFrom(INDEX_URL, BRIDGE_CHANNELS.writeKeyboardMap, {}) as Promise<unknown>;

    // The whole message is the fixed one, so no path, channel or code rides in it.
    await expect(writing).rejects.toThrow(
      /^The operating system refused this request; main's log has why\.$/,
    );
    expect(JSON.stringify(log.write.mock.calls)).toContain(userData);
  });

  it("negative control: answers a failure main wrote with that failure itself", async () => {
    const opening = invokeFrom(INDEX_URL, BRIDGE_CHANNELS.openExternal, 7) as Promise<unknown>;

    await expect(opening).rejects.toBeInstanceOf(TypeError);
    await expect(opening).rejects.toThrow(/^An outside address is a string\.$/);
  });

  it("answers a failed opening on the synchronous channel rather than leaving the page waiting", () => {
    const openSubscription = electronMock.ipcListeners.get(OPEN_DAEMON_SUBSCRIPTION_CHANNEL);
    if (openSubscription === undefined) {
      throw new Error(`nothing answers ${OPEN_DAEMON_SUBSCRIPTION_CHANNEL}`);
    }
    // A sender that cannot be sent to throws as the status topic delivers its first state.
    const DISPOSED_FRAME = "Render frame was disposed before WebFrameMain could be accessed";
    const event = {
      senderFrame: { url: INDEX_URL },
      sender: {
        id: 1,
        on: () => undefined,
        once: () => undefined,
        send: () => {
          throw new Error(DISPOSED_FRAME);
        },
      },
      returnValue: undefined as unknown,
    };
    const request = {
      subscriptionId: "6c1f3b1e-8a39-4f43-9d1e-2b6f0a4c5d7e",
      event: "daemon.status",
      params: {},
    };
    openSubscription(event as never, request as never);

    expect(event.returnValue).toStrictEqual({ outcome: "failed", message: DISPOSED_FRAME });
    expect(log.write).toHaveBeenCalledTimes(1);
  });
});
