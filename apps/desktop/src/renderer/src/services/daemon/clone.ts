import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { ProjectCloneStatus } from "@ai-sidekicks/contracts/repo/clone";
import { PROJECT_CLONE_STREAM } from "#shared/daemon/streams.js";
import { latestFrames, type FrameReply, type SharedFrames } from "./latest-frame.js";

/** The current clone result or the state of its failed observation. */
export type CloneReading = FrameReply<ProjectCloneStatus>;

const clones: SharedFrames<ProjectId, ProjectCloneStatus> = latestFrames(
  PROJECT_CLONE_STREAM,
  (projectId: ProjectId) => ({ projectId }),
);

/** A send joins the same progress reading as every view of this project. */
export const watchProjectClone: typeof clones.watch = clones.watch;

/** Retry the shared observation after the service stops reporting progress. */
export const rereadProjectClone: typeof clones.reread = clones.reread;
