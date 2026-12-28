import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { ProjectCloneStatus } from "@ai-sidekicks/contracts/repo/clone";
import { PROJECT_CLONE_STREAM } from "#shared/daemon/streams.js";
import { latestFramesById, type FrameReply } from "./latest-frame.js";

/** The current clone result or the state of its failed observation. */
export type CloneReading = FrameReply<ProjectCloneStatus>;

/** A send joins the same progress reading as every view of this project. */
export const { watch: watchProjectClone, reread: rereadProjectClone } = latestFramesById(
  PROJECT_CLONE_STREAM,
  (projectId: ProjectId) => ({ projectId }),
);
