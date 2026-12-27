import type {
  PreviewChosenFile,
  PreviewFileChooserMode,
  PreviewScreencastElement,
  PreviewScreencastFileChooseRequest,
} from "@ai-sidekicks/contracts/preview/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";
import type { PlatformBridge } from "../../platform/bridge.js";
import { callDaemon, type DaemonReply } from "../../daemon/reply.js";
import { writeUpload } from "./upload.js";

/** The authenticated trigger and the browser's own picker constraints. */
export type PageChooser = Extract<PreviewScreencastElement, { kind: "fileChooser" }>;

const NO_FOLDER = "This browser can't pick a folder. Use the phone app or desktop.";

/** Invoke synchronously in the initiating press. Closing the host withdraws the pending choice. */
export function chooseFiles(
  signal: AbortSignal,
  mode: PreviewFileChooserMode,
  accept?: string,
  owner: Document = document,
): Promise<readonly File[]> {
  return new Promise((resolve, reject) => {
    if (signal.aborted) {
      resolve([]);
      return;
    }
    const input = owner.createElement("input");
    input.type = "file";
    if (mode === "selectFolder") {
      if (!offersFolders(input)) {
        reject(new Error(NO_FOLDER));
        return;
      }
      input.webkitdirectory = true;
    }
    input.multiple = mode === "selectMultiple";
    if (accept) input.accept = accept;
    input.hidden = true;
    const clean = (): void => {
      signal.removeEventListener("abort", cancel);
      input.removeEventListener("change", change);
      input.removeEventListener("cancel", cancel);
      input.remove();
    };
    const cancel = (): void => {
      clean();
      resolve([]);
    };
    const change = (): void => {
      const files = Array.from(input.files ?? []);
      clean();
      resolve(files);
    };
    signal.addEventListener("abort", cancel, { once: true });
    input.addEventListener("change", change);
    input.addEventListener("cancel", cancel);
    owner.body.append(input);
    try {
      if (typeof input.showPicker === "function") input.showPicker();
      else input.click();
    } catch (error) {
      clean();
      reject(error);
    }
  });
}

/** A canceled or failed pick still answers the chooser with no files. */
export async function chooseForPage(
  destination: Destination,
  chooser: PageChooser,
  signal: AbortSignal,
): Promise<{ choice: PreviewScreencastFileChooseRequest; notice?: string } | { needsPress: true }> {
  const cancel: PreviewScreencastFileChooseRequest = {
    files: [],
    pageId: chooser.pageId,
    messageId: chooser.messageId,
    ...("sessionId" in destination ? { sessionId: destination.sessionId } : {}),
  };
  try {
    const picked = await chooseFiles(signal, chooser.mode, chooser.accept, destination.document);
    if (!picked.length || signal.aborted) return { choice: cancel };
    const files: PreviewChosenFile[] = [];
    let folderName: string | undefined;
    const selection = picked.map((file) => {
      if (chooser.mode !== "selectFolder") return { file, path: undefined };
      const segments = file.webkitRelativePath.split("/");
      const root = segments.shift();
      if (
        !root ||
        root === "." ||
        root === ".." ||
        root.includes("\\") ||
        (folderName !== undefined && root !== folderName) ||
        segments.at(-1) !== file.name ||
        segments.some((part) => !part || part === "." || part === ".." || part.includes("\\"))
      )
        throw new Error(NO_FOLDER);
      folderName = root;
      return { file, path: segments.join("/") };
    });
    for (const { file, path } of selection) {
      if (signal.aborted) return { choice: cancel };
      const complete = await stage(destination, chooser, file, signal);
      if (complete.status === "refused") return { choice: cancel, notice: complete.refusal.detail };
      files.push({ artifactId: complete.value, ...(path === undefined ? {} : { path }) });
    }
    return {
      choice: signal.aborted
        ? cancel
        : { ...cancel, files, ...(folderName === undefined ? {} : { folderName }) },
    };
  } catch (error) {
    if (
      error instanceof (destination.document.defaultView?.DOMException ?? DOMException) &&
      error.name === "NotAllowedError"
    )
      return { needsPress: true };
    return {
      choice: cancel,
      notice:
        error instanceof Error && error.message === NO_FOLDER
          ? NO_FOLDER
          : "Couldn’t choose files.",
    };
  }
}

// Some mobile file pickers expose webkitdirectory while silently returning a file.
function offersFolders(input: HTMLInputElement): boolean {
  if (!("webkitdirectory" in input)) return false;
  const agent = navigator.userAgent;
  if (
    /iPhone|iPad|iPod/u.test(agent) ||
    (/Macintosh/u.test(agent) && navigator.maxTouchPoints > 1)
  ) {
    const version = /OS (\d+)_(\d+)/u.exec(agent) ?? /Version\/(\d+)\.(\d+)/u.exec(agent);
    return (
      version !== null &&
      (Number(version[1]) > 18 || (Number(version[1]) === 18 && Number(version[2]) >= 4))
    );
  }
  if (!agent.includes("Android")) return true;
  const samsung = /SamsungBrowser\/(\d+)/u.exec(agent);
  if (samsung) return Number(samsung[1]) >= 29;
  const firefox = /Firefox\/(\d+)/u.exec(agent);
  if (firefox) return Number(firefox[1]) >= 142;
  return Number(/Chrome\/(\d+)/u.exec(agent)?.[1]) >= 132;
}

/** A sign-in page has no session. Its owner must take the file for that exact page and input. */
type Destination = { bridge: PlatformBridge; sessionId?: SessionId; document: Document };

async function stage(
  destination: Destination,
  chooser: PageChooser,
  file: File,
  signal: AbortSignal,
): Promise<DaemonReply<ArtifactId>> {
  const { bridge, sessionId } = destination;
  const ready = await writeUpload(
    bridge,
    sessionId ?? { pageId: chooser.pageId, messageId: chooser.messageId },
    file,
    crypto.randomUUID(),
    signal,
  );
  if (ready.status === "refused") return ready;
  const complete = await callDaemon(
    bridge,
    sessionId ? "artifact.ingest.complete" : "preview.screencast.file.stage.complete",
    { ingestId: ready.value },
  );
  if (complete.status === "refused") return complete;
  return { status: "served", value: complete.value.artifactId };
}
