import type { SkillListResponse } from "@ai-sidekicks/contracts/skill";
import { SKILL_LIST_STREAM } from "#shared/daemon/streams.js";
import type { SkillListFeed } from "#renderer/store/skills/list.js";
import { BridgeFeeds } from "./bridge-feeds.js";
import { followCatalog } from "./catalog.js";
import { callDaemon } from "./reply.js";

/** The service's skill list, opened once while this bridge has readers. */
export const skillListFeedFor: BridgeFeeds<SkillListFeed>["feedFor"] =
  new BridgeFeeds<SkillListFeed>(
    (bridge) => (onFrame) =>
      followCatalog<SkillListResponse>(
        bridge,
        SKILL_LIST_STREAM,
        (send, end) => bridge.daemon.subscribe(SKILL_LIST_STREAM, {}, send, end),
        (signal) => callDaemon(bridge, "skill.list", {}, { signal }),
        ({ skills }) => onFrame({ kind: "list", skills }),
        (refusal, retryStanding) => onFrame({ retryStanding, kind: "lost", refusal }),
      ),
  ).feedFor;
