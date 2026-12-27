import { randomUUID } from "node:crypto";
import { statfs, rm } from "node:fs/promises";
import { join } from "node:path";
import type { DownloadItem } from "electron";
import {
  PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES,
  type PreviewDownloadState,
  type PreviewStagedFileId,
} from "@ai-sidekicks/contracts/preview/page-host";
import type { PreviewInputMessageId, PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import type { MainDaemonClient } from "../daemon/client/process.js";

interface Staging {
  readonly client: MainDaemonClient;
  readonly release: () => void;
  readonly folder: string;
  readonly pageId: PreviewPageId;
  readonly messageId: PreviewInputMessageId | null;
  readonly signal: AbortSignal;
  readonly onFailure: (message: string) => void;
}

/** A download that followed a tool input never opens a local chooser. Chromium writes only
 * to a random name in the service's folder, and the service decides whether to keep it. */
export function stageDownload(
  item: DownloadItem,
  { client, folder, pageId, messageId, signal, onFailure, release }: Staging,
): void {
  const fileId = randomUUID() as PreviewStagedFileId;
  const fileName = item.getFilename();
  const path = join(folder, fileId);
  const transfer = { pageId, fileId, fileName, ...(messageId === null ? {} : { messageId }) };
  let done = false;
  let registered = false;
  let checking = false;
  let stopped: PreviewDownloadState | undefined;
  const check = (): void => {
    if (!registered || checking || stopped || done) return;
    checking = true;
    void statfs(folder)
      .then(
        ({ bavail, bsize }) => {
          if (done || stopped) return;
          const remaining = Math.max(0, item.getTotalBytes() - item.getReceivedBytes());
          if (bavail * bsize - remaining < PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES) {
            stopped = "lowDiskSpace";
            item.cancel();
          } else if (item.isPaused()) item.resume();
        },
        () => {
          if (done || stopped) return;
          stopped = "interrupted";
          item.cancel();
          onFailure("Couldn’t check free space for a Preview download.");
        },
      )
      .finally(() => {
        checking = false;
      });
  };
  const cancel = (): void => {
    if (done || stopped) return;
    stopped = "interrupted";
    item.cancel();
  };
  item.setSavePath(path);
  const started = client
    .call("preview.page.download.report", { ...transfer, state: "started" })
    .then(
      ({ verdict }) => verdict === "accepted",
      () => false,
    );
  signal.addEventListener("abort", cancel, { once: true });
  item.once("done", (_event, state) => {
    done = true;
    signal.removeEventListener("abort", cancel);
    const report = async (): Promise<void> => {
      let accepted = false;
      try {
        if (!(await started)) return;
        const { verdict } = await client.call("preview.page.download.report", {
          ...transfer,
          state: stopped ?? state,
        });
        accepted = verdict === "accepted" && state === "completed" && !stopped;
      } finally {
        if (!accepted)
          await Promise.all([rm(path, { force: true }), rm(`${path}.crdownload`, { force: true })]);
      }
    };
    void report()
      .catch(() => {
        onFailure("Couldn’t finish a staged Preview download.");
      })
      .finally(release);
  });
  item.on("updated", check);
  item.pause();
  void started.then((accepted) => {
    if (!accepted) {
      cancel();
      if (!signal.aborted) onFailure("Couldn’t start a Preview download.");
      return;
    }
    registered = true;
    check();
  });
}
