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
  readonly folder: string;
  readonly pageId: PreviewPageId;
  readonly messageId: PreviewInputMessageId;
  readonly onFailure: (message: string) => void;
}

/** A download that followed a tool input never opens a local chooser. Chromium writes only
 * to a random name in the service's folder, and the service decides whether to keep it. */
export function stageDownload(
  item: DownloadItem,
  { client, folder, pageId, messageId, onFailure }: Staging,
): void {
  const fileId = randomUUID() as PreviewStagedFileId;
  const fileName = item.getFilename();
  const path = join(folder, fileId);
  let done = false;
  let checking = false;
  let stopped: PreviewDownloadState | undefined;
  const check = (): void => {
    if (checking || stopped || done) return;
    checking = true;
    void statfs(folder)
      .then(
        ({ bavail, bsize }) => {
          if (done) return;
          const remaining = Math.max(0, item.getTotalBytes() - item.getReceivedBytes());
          if (bavail * bsize - remaining < PREVIEW_STAGING_FREE_SPACE_FLOOR_BYTES) {
            stopped = "lowDiskSpace";
            item.cancel();
          } else if (item.isPaused()) item.resume();
        },
        () => {
          if (done) return;
          stopped = "interrupted";
          item.cancel();
          onFailure("Couldn’t check free space for a Preview download.");
        },
      )
      .finally(() => {
        checking = false;
      });
  };
  item.setSavePath(path);
  item.once("done", (_event, state) => {
    done = true;
    const report = async (): Promise<void> => {
      let accepted = false;
      try {
        const { verdict } = await client.call("preview.page.download.report", {
          pageId,
          messageId,
          fileId,
          fileName,
          state: stopped ?? state,
        });
        accepted = verdict === "accepted" && state === "completed" && !stopped;
      } finally {
        if (!accepted) await rm(path, { force: true });
      }
    };
    void report().catch(() => {
      onFailure("Couldn’t finish a staged Preview download.");
    });
  });
  item.on("updated", check);
  item.pause();
  check();
}
