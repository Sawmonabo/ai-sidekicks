// The service's projects, read off `project.subscribe`: the whole list when the stream opens and
// again on each change. A re-open the daemon refuses is handed on as the list being lost, with
// whether the feed still opens it again by itself. A stream that ends is opened again and restates
// the list.

import type { ProjectList } from "@ai-sidekicks/contracts/project";

import { PROJECT_LIST_STREAM } from "#shared/daemon/streams.js";
import {
  projectLists,
  type ProjectListFeed,
  type ProjectListFrame,
} from "#renderer/store/projects/list.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { BridgeFeeds, currentListFeed } from "./bridge-feeds.js";

/** The project list shared by readers of this bridge. */
export const projectListFeedFor: (bridge: PlatformBridge) => ProjectListFeed = new BridgeFeeds(
  (bridge) =>
    currentListFeed<ProjectListFrame>(
      bridge,
      PROJECT_LIST_STREAM,
      projectLists,
      (payload, isCurrent) => ({
        kind: "list",
        isCurrent,
        projects: (payload as ProjectList).projects,
      }),
      (_refusal, retryStanding) => ({ kind: "lost", retryStanding }),
    ),
).feedFor;
