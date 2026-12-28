// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// `transcript.search`: one session's own search over every row it holds, loaded on screen or not.

import type { EventCursor, SessionId } from "../session/id.js";
import type { SearchMatchRange } from "../session/methods.js";

/** The nonspacing marks omitted by Find, by code point. JavaScript has no combining class API. */
export const DROPPED_SEARCH_MARKS = [
  768, 769, 770, 771, 772, 773, 774, 775, 776, 777, 778, 779, 780, 781, 782, 783, 784, 785, 786,
  787, 788, 789, 790, 791, 792, 793, 794, 795, 796, 797, 798, 799, 800, 801, 802, 803, 804, 805,
  806, 807, 808, 809, 810, 811, 812, 813, 814, 815, 816, 817, 818, 819, 825, 826, 827, 828, 829,
  830, 831, 832, 833, 834, 835, 836, 837, 838, 839, 840, 841, 842, 843, 844, 845, 846, 847, 848,
  849, 850, 851, 852, 853, 854, 855, 856, 857, 858, 859, 860, 861, 862, 863, 864, 865, 866, 867,
  868, 869, 870, 871, 872, 873, 874, 875, 876, 877, 878, 879, 1155, 1156, 1157, 1158, 1159, 1425,
  1426, 1427, 1428, 1429, 1430, 1431, 1432, 1433, 1434, 1435, 1436, 1437, 1438, 1439, 1440, 1441,
  1442, 1443, 1444, 1445, 1446, 1447, 1448, 1449, 1450, 1451, 1452, 1453, 1454, 1455, 1456, 1457,
  1458, 1459, 1460, 1461, 1462, 1463, 1464, 1465, 1466, 1467, 1468, 1469, 1471, 1473, 1474, 1476,
  1477, 1479, 1552, 1553, 1554, 1555, 1556, 1557, 1558, 1559, 1560, 1561, 1562, 1611, 1612, 1613,
  1614, 1615, 1616, 1617, 1618, 1619, 1620, 1621, 1622, 1623, 1624, 1625, 1626, 1627, 1628, 1629,
  1630, 1631, 1648, 1750, 1751, 1752, 1753, 1754, 1755, 1756, 1759, 1760, 1761, 1762, 1763, 1764,
  1767, 1768, 1770, 1771, 1772, 1773, 1840, 1841, 1842, 1843, 1844, 1845, 1846, 1847, 1848, 1849,
  1850, 1851, 1852, 1853, 1854, 1855, 1856, 1857, 1858, 1859, 1860, 1861, 1862, 1863, 1864, 1865,
  1866, 2027, 2028, 2029, 2030, 2031, 2032, 2033, 2034, 2035, 2045, 2070, 2071, 2072, 2073, 2075,
  2076, 2077, 2078, 2079, 2080, 2081, 2082, 2083, 2085, 2086, 2087, 2089, 2090, 2091, 2092, 2093,
  2137, 2138, 2139, 2199, 2200, 2201, 2202, 2203, 2204, 2205, 2206, 2207, 2250, 2251, 2252, 2253,
  2254, 2255, 2256, 2257, 2258, 2259, 2260, 2261, 2262, 2263, 2264, 2265, 2266, 2267, 2268, 2269,
  2270, 2271, 2272, 2273, 2275, 2276, 2277, 2278, 2279, 2280, 2281, 2282, 2283, 2284, 2285, 2286,
  2287, 2288, 2289, 2290, 2291, 2292, 2293, 2294, 2295, 2296, 2297, 2298, 2299, 2300, 2301, 2302,
  2303, 2385, 2386, 2387, 2388, 2558, 3864, 3865, 3893, 3895, 3897, 3970, 3971, 3974, 3975, 4038,
  4237, 4957, 4958, 4959, 6109, 6155, 6156, 6157, 6159, 6313, 6457, 6458, 6459, 6679, 6680, 6773,
  6774, 6775, 6776, 6777, 6778, 6779, 6780, 6783, 6832, 6833, 6834, 6835, 6836, 6837, 6838, 6839,
  6840, 6841, 6842, 6843, 6844, 6845, 6847, 6848, 6849, 6850, 6851, 6852, 6853, 6854, 6855, 6856,
  6857, 6858, 6859, 6860, 6861, 6862, 6863, 6864, 6865, 6866, 6867, 6868, 6869, 6870, 6871, 6872,
  6873, 6874, 6875, 6876, 6877, 6880, 6881, 6882, 6883, 6884, 6885, 6886, 6887, 6888, 6889, 6890,
  6891, 7019, 7020, 7021, 7022, 7023, 7024, 7025, 7026, 7027, 7376, 7377, 7378, 7381, 7382, 7383,
  7384, 7385, 7386, 7387, 7388, 7389, 7390, 7391, 7392, 7405, 7412, 7416, 7417, 7616, 7617, 7618,
  7619, 7620, 7621, 7622, 7623, 7624, 7625, 7626, 7627, 7628, 7629, 7630, 7631, 7632, 7633, 7634,
  7635, 7636, 7637, 7638, 7639, 7640, 7641, 7642, 7643, 7644, 7645, 7646, 7647, 7648, 7649, 7650,
  7651, 7652, 7653, 7654, 7655, 7656, 7657, 7658, 7659, 7660, 7661, 7662, 7663, 7664, 7665, 7666,
  7667, 7668, 7669, 7670, 7671, 7672, 7673, 7674, 7675, 7676, 7677, 7678, 7679, 8400, 8401, 8404,
  8405, 8406, 8407, 8411, 8412, 8417, 8423, 8424, 8425, 8428, 8429, 8430, 8431, 8432, 11503, 11504,
  11505, 11744, 11745, 11746, 11747, 11748, 11749, 11750, 11751, 11752, 11753, 11754, 11755, 11756,
  11757, 11758, 11759, 11760, 11761, 11762, 11763, 11764, 11765, 11766, 11767, 11768, 11769, 11770,
  11771, 11772, 11773, 11774, 11775, 12330, 12331, 12332, 12333, 42607, 42612, 42613, 42614, 42615,
  42616, 42617, 42618, 42619, 42620, 42621, 42654, 42655, 42736, 42737, 43232, 43233, 43234, 43235,
  43236, 43237, 43238, 43239, 43240, 43241, 43242, 43243, 43244, 43245, 43246, 43247, 43248, 43249,
  43307, 43308, 43309, 43696, 43698, 43699, 43700, 43703, 43704, 43710, 43711, 43713, 64286, 65024,
  65025, 65026, 65027, 65028, 65029, 65030, 65031, 65032, 65033, 65034, 65035, 65036, 65037, 65038,
  65039, 65056, 65057, 65058, 65059, 65060, 65061, 65062, 65063, 65064, 65065, 65066, 65067, 65068,
  65069, 65070, 65071, 66045, 66272, 66422, 66423, 66424, 66425, 66426, 68109, 68111, 68152, 68154,
  68325, 68326, 68900, 68901, 68902, 68903, 68969, 68970, 68971, 68972, 68973, 69291, 69292, 69370,
  69371, 69373, 69374, 69375, 69446, 69447, 69448, 69449, 69450, 69451, 69452, 69453, 69454, 69455,
  69456, 69506, 69507, 69508, 69509, 69888, 69889, 69890, 70502, 70503, 70504, 70505, 70506, 70507,
  70508, 70512, 70513, 70514, 70515, 70516, 70750, 92976, 92977, 92978, 92979, 92980, 92981, 92982,
  119163, 119164, 119165, 119166, 119167, 119168, 119169, 119170, 119173, 119174, 119175, 119176,
  119177, 119178, 119179, 119210, 119211, 119212, 119213, 119362, 119363, 119364, 122880, 122881,
  122882, 122883, 122884, 122885, 122886, 122888, 122889, 122890, 122891, 122892, 122893, 122894,
  122895, 122896, 122897, 122898, 122899, 122900, 122901, 122902, 122903, 122904, 122907, 122908,
  122909, 122910, 122911, 122912, 122913, 122915, 122916, 122918, 122919, 122920, 122921, 122922,
  123023, 123184, 123185, 123186, 123187, 123188, 123189, 123190, 123566, 123628, 123629, 123630,
  123631, 124140, 124141, 124142, 124143, 124398, 124399, 124643, 124646, 124654, 124655, 124661,
  125136, 125137, 125138, 125139, 125140, 125141, 125142, 125252, 125253, 125254, 125255, 125256,
  125257, 917760, 917761, 917762, 917763, 917764, 917765, 917766, 917767, 917768, 917769, 917770,
  917771, 917772, 917773, 917774, 917775, 917776, 917777, 917778, 917779, 917780, 917781, 917782,
  917783, 917784, 917785, 917786, 917787, 917788, 917789, 917790, 917791, 917792, 917793, 917794,
  917795, 917796, 917797, 917798, 917799, 917800, 917801, 917802, 917803, 917804, 917805, 917806,
  917807, 917808, 917809, 917810, 917811, 917812, 917813, 917814, 917815, 917816, 917817, 917818,
  917819, 917820, 917821, 917822, 917823, 917824, 917825, 917826, 917827, 917828, 917829, 917830,
  917831, 917832, 917833, 917834, 917835, 917836, 917837, 917838, 917839, 917840, 917841, 917842,
  917843, 917844, 917845, 917846, 917847, 917848, 917849, 917850, 917851, 917852, 917853, 917854,
  917855, 917856, 917857, 917858, 917859, 917860, 917861, 917862, 917863, 917864, 917865, 917866,
  917867, 917868, 917869, 917870, 917871, 917872, 917873, 917874, 917875, 917876, 917877, 917878,
  917879, 917880, 917881, 917882, 917883, 917884, 917885, 917886, 917887, 917888, 917889, 917890,
  917891, 917892, 917893, 917894, 917895, 917896, 917897, 917898, 917899, 917900, 917901, 917902,
  917903, 917904, 917905, 917906, 917907, 917908, 917909, 917910, 917911, 917912, 917913, 917914,
  917915, 917916, 917917, 917918, 917919, 917920, 917921, 917922, 917923, 917924, 917925, 917926,
  917927, 917928, 917929, 917930, 917931, 917932, 917933, 917934, 917935, 917936, 917937, 917938,
  917939, 917940, 917941, 917942, 917943, 917944, 917945, 917946, 917947, 917948, 917949, 917950,
  917951, 917952, 917953, 917954, 917955, 917956, 917957, 917958, 917959, 917960, 917961, 917962,
  917963, 917964, 917965, 917966, 917967, 917968, 917969, 917970, 917971, 917972, 917973, 917974,
  917975, 917976, 917977, 917978, 917979, 917980, 917981, 917982, 917983, 917984, 917985, 917986,
  917987, 917988, 917989, 917990, 917991, 917992, 917993, 917994, 917995, 917996, 917997, 917998,
  917999,
] as const;

/** Persisted rows searched by the session index, including folded and unloaded messages. */
export const TRANSCRIPT_SEARCH_EVENTS = [
  "user.message.sent",
  "agent.message.sent",
  "agent.toolCall.invoked",
  "session.tool.updated",
  "agent.toolCall.completed",
  "agent.toolCall.failed",
  "agent.command.ended",
  "agent.thinking.updated",
  "session.created",
  "agent.providerBinding.changed",
  "agent.providerBinding.changeFailed",
  "session.context.compacted",
  "session.restore.completed",
  "agent.run.stepLimit.reached",
  "session.spendLimit.reached",
  "session.exchange.ended",
  "agent.turn.interrupted",
  "agent.children.stopped",
  "agent.run.tokenLimit.reached",
  "session.notice.posted",
  "git.settled",
  "session.sideQuestion.answered",
  "session.goal.updated",
  "session.goal.cleared",
  "approval.reviewer.flagged",
  "agent.turn.rerouted",
  "agent.run.recoverySteps.added",
  "agent.run.failed",
  "worktree.bound",
  "workspace.prepared",
  "worktree.retired",
  "session.sweptToCheckout",
  "session.converted",
] as const;

/** The chat's conversion receipt, followed by its copy counts. */
export const CONVERTED_TO_PROJECT_LABEL = "Converted to project" as const;

/** The words queued for the next provider input after a conversion left files behind. */
export const CONVERSION_NOTE_LABEL = "Note to the sidekick" as const;

/** The interruption labels used by the conversation and its search. */
export const TURN_INTERRUPTED_LABEL = "Turn interrupted" as const;

/** How an interruption names one running child after the count. */
export const RUNNING_CHILD_LABEL = "sidekick still running" as const;

/** How an interruption names several running children after the count. */
export const RUNNING_CHILDREN_LABEL = "sidekicks still running" as const;

/** The label for a stop that ended child runs. */
export const CHILDREN_STOPPED_LABEL = "Sidekicks stopped" as const;

/** The label for a stop that left resumable child runs. */
export const CHILDREN_INTERRUPTED_LABEL = "Sidekicks interrupted" as const;

/** Process signals in the words shown by the conversation and its search. */
export const PROCESS_SIGNAL_WORDS = [
  ["SIGKILL", "killed by the system"],
  ["SIGTERM", "told to stop"],
  ["SIGINT", "interrupted"],
  ["SIGHUP", "its terminal closed"],
  ["SIGQUIT", "told to quit"],
  ["SIGABRT", "stopped on an internal error"],
  ["SIGSEGV", "crashed on a memory error"],
  ["SIGBUS", "crashed on a memory error"],
  ["SIGILL", "crashed on an invalid instruction"],
  ["SIGFPE", "crashed on an arithmetic error"],
  ["SIGPIPE", "its output was closed"],
  ["SIGXCPU", "ran past its processor time limit"],
  ["SIGXFSZ", "ran past its file size limit"],
] as const;

/** The explanation when the signal has no more specific display name. */
export const UNNAMED_PROCESS_SIGNAL = "stopped by a system signal" as const;

/** The notice a protected operation leaves in the main checkout. */
export const MAIN_CHECKOUT_OPERATION_LABEL = "started in main checkout · Left as it is" as const;

/** The start of a successful switch. */
export const SWITCHED_TO_LABEL = "Switched to" as const;

/** The start of a successful current-account change. */
export const ACCOUNT_SWITCH_LABEL = "Switched all sessions to" as const;

/** How the destination picked up the conversation. */
export const SWITCH_BRIEF_LABEL = "continued from a brief" as const;

/** The words after the count of one loss. */
export const SWITCH_LOSS_LABEL = "thing did not carry over" as const;

/** The words after a count of several losses. */
export const SWITCH_LOSSES_LABEL = "things did not carry over" as const;

/** The start of a failed switch. */
export const SWITCH_TO_LABEL = "Switch to" as const;

/** The word after a failed switch's destination. */
export const SWITCH_FAILED_LABEL = "failed" as const;

/** A provider used a different output speed than requested. */
export const OUTPUT_SPEED_CHANGED_LABEL = "Output speed changed" as const;

/** The destination of a switch to the model's own context window. */
export const DEFAULT_CONTEXT_LABEL = "default context" as const;

/** A switch destination with no account name to show. */
export const SWITCH_OTHER_ACCOUNT_LABEL = "another account" as const;

/** A switch destination whose account is no longer registered. */
export const SWITCH_REMOVED_ACCOUNT_LABEL = "Removed account" as const;

/** The expanded list of what a hand-over could not carry. */
export const SWITCH_LOSS_WORDS = [
  ["providerPrivateReasoning", "Private reasoning"],
  ["contextTruncated", "Older exchanges"],
  ["toolCallHistoryRepaired", "Incomplete tool calls"],
  ["conversationHistorySummarized", "Earlier exchanges word for word"],
  ["helperConversations", "Sidekick conversations"],
  ["toolOutputBodies", "Full tool output"],
  ["liveToolCalls", "Tool calls in progress"],
  ["providerSkillAndCommandNames", "Provider skills and commands"],
  ["turnContentUnavailable", "Unavailable turn content"],
] as const;

/** The reason a switch failed, with the account's specific state where known. */
export const SWITCH_FAILURE_WORDS = [
  ["providerUnavailable", "provider unavailable"],
  ["modelUnavailable", "model unavailable"],
  ["accountUnavailable", "account unavailable"],
  ["outputSpeedUnavailable", "output speed unavailable"],
  ["interruptRefused", "could not interrupt the current turn"],
  ["targetUnstartable", "could not start the new conversation"],
  ["reauthRequired", "login expired"],
  ["homeMissing", "account folder missing"],
  ["indeterminate", "could not check the login"],
  ["notRegistered", "account no longer registered"],
] as const;

/** The compaction line shared by the transcript and its search index. */
export const COMPACTION_LABEL = "Context compacted" as const;

/** The step limit line shared by the transcript and its search index. */
export const STEP_LIMIT_LABEL = "Step limit reached" as const;

/** The spend limit line shared by the transcript and its search index. */
export const SPEND_LIMIT_LABEL = "Spend limit reached" as const;

/** The spend interruption line shared by the transcript and its search index. */
export const SPEND_INTERRUPTION_LABEL = "Stopped at the spend limit" as const;

/** The token limit line shared by the transcript and its search index. */
export const TOKEN_LIMIT_LABEL = "Token limit reached" as const;

/** The named voice actions and gestures shared by the composer, transcript and index. */
export const VOICE_DICTATE_LABEL = "Dictate" as const;

/** A spoken exchange. */
export const VOICE_CALL_LABEL = "Live call" as const;

/** Hold to speak. */
export const VOICE_HOLD_HINT = "Hold Space to talk" as const;

/** Tap to speak in an empty draft. */
export const VOICE_TAP_HINT = "Tap Space to talk" as const;

/** The voice ended line shared by the transcript and its search index. */
export const VOICE_ENDED_LABEL = "Voice ended" as const;

/** The side question line shared by the transcript and its search index. */
export const SIDE_QUESTION_LABEL = "Side question · not in this conversation" as const;

/** The goal updated line shared by the transcript and its search index. */
export const GOAL_UPDATED_LABEL = "Goal updated" as const;

/** The goal set line shared by the transcript and its search index. */
export const GOAL_SET_LABEL = "Goal set" as const;

/** The goal paused line shared by the transcript and its search index. */
export const GOAL_PAUSED_LABEL = "Goal paused" as const;

/** The goal blocked line shared by the transcript and its search index. */
export const GOAL_BLOCKED_LABEL = "Goal blocked" as const;

/** The goal budget line shared by the transcript and its search index. */
export const GOAL_BUDGET_LABEL = "Goal stopped · budget limit reached" as const;

/** The goal usage line shared by the transcript and its search index. */
export const GOAL_USAGE_LABEL = "Goal stopped · usage limit reached" as const;

/** The goal completed line shared by the transcript and its search index. */
export const GOAL_COMPLETED_LABEL = "Goal completed" as const;

/** The goal impossible line shared by the transcript and its search index. */
export const GOAL_IMPOSSIBLE_LABEL = "Goal impossible" as const;

/** The goal cleared line shared by the transcript and its search index. */
export const GOAL_CLEARED_LABEL = "Goal cleared" as const;

/** The goal not met line shared by the transcript and its search index. */
export const GOAL_NOT_MET_LABEL = "Goal not met · still active" as const;

/** The goal check unfinished line shared by the transcript and its search index. */
export const GOAL_CHECK_UNFINISHED_LABEL = "Goal check did not finish · still active" as const;

/** The conversation reloaded line shared by the transcript and its search index. */
export const CONVERSATION_RELOADED_LABEL = "Sidekicks reloaded" as const;

/** The review started line shared by the transcript and its search index. */
export const REVIEW_STARTED_LABEL = "Review started" as const;

/** The review finished line shared by the transcript and its search index. */
export const REVIEW_FINISHED_LABEL = "Review finished" as const;

/** The review warning line shared by the transcript and its search index. */
export const REVIEW_WARNING_LABEL = "Review warning" as const;

/** The review required line shared by the transcript and its search index. */
export const REVIEW_REQUIRED_LABEL = "Review required" as const;

/** The model switched line shared by the transcript and its search index. */
export const MODEL_SWITCHED_LABEL = "Model switched" as const;

/** The fast output unavailable line shared by the transcript and its search index. */
export const FAST_OUTPUT_UNAVAILABLE_LABEL =
  "Fast output is not available on this model · running at standard speed" as const;

/** The turn ended line shared by the transcript and its search index. */
export const TURN_ENDED_LABEL = "Turn ended" as const;

/** The wsl not answering line shared by the transcript and its search index. */
export const WSL_NOT_ANSWERING_LABEL =
  "WSL is not answering. Restarting Windows brings it back." as const;

/** The provider restarted line shared by the transcript and its search index. */
export const PROVIDER_RESTARTED_LABEL = "Restarted" as const;

/** The provider crash loop line shared by the transcript and its search index. */
export const PROVIDER_CRASH_LOOP_LABEL = "Not restarted" as const;

/** The conversation and search join these labels to the recorded worktree names. */
export const WORKTREE_LABEL = "Worktree" as const;

/** Between the new checkout's name and the ref it started from. */
export const CREATED_OFF_LABEL = "created off" as const;

/** After the retired checkout's name. */
export const REMOVED_LABEL = "removed" as const;

/** A requested move to another checkout. */
export const MOVED_TO_WORKTREE_LABEL = "Moved to worktree" as const;

/** A requested move to the project's own checkout. */
export const MOVED_TO_REPO_ROOT_LABEL = "Moved to the repo root" as const;

/** The swept to checkout line shared by the transcript and its search index. */
export const SWEPT_TO_CHECKOUT_LABEL = "Worktree removed · Moved back to the repo root" as const;

/** The worktree rebuilt line shared by the transcript and its search index. */
export const WORKTREE_REBUILT_LABEL = "Worktree rebuilt from" as const;

/** The forked from line shared by the transcript and its search index. */
export const FORKED_FROM_LABEL = "Forked from" as const;

/** The captures left behind line shared by the transcript and its search index. */
export const CAPTURES_LEFT_BEHIND_LABEL = "Earlier undo points left in" as const;

/**
 * The order to walk matching rows in one session.
 */
export type TranscriptSearchOrder = "oldestFirst" | "newestFirst";
/**
 * One page of hits and the number of matching rows within the bounds, split on `hasMore`.
 */
export type TranscriptSearchResponse =
  | {
      /**
       * Matching rows within the bounds, across all pages.
       */
      matchCount: number;
      /**
       * The hits in the requested order.
       *
       * @minItems 1
       * @maxItems 256
       */
      hits: [TranscriptSearchHit, ...TranscriptSearchHit[]];
      /**
       * More hits follow.
       */
      hasMore: true;
      /**
       * Where to continue.
       */
      nextCursor: EventCursor;
    }
  | {
      /**
       * Matching rows within the bounds, across all pages.
       */
      matchCount: number;
      /**
       * The hits in the requested order.
       *
       * @maxItems 256
       */
      hits: TranscriptSearchHit[];
      /**
       * No hits follow.
       */
      hasMore: false;
    };

/**
 * Search the rows strictly between the cursors, reaching either end when its cursor is absent.
 */
export interface TranscriptSearchRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The text to find.
   */
  query: string;
  /**
   * The number locale used to render the conversation's counts, absent for plain digits.
   */
  numberLocale?: string;
  /**
   * The order of the hits, independent of the bounds.
   */
  order: TranscriptSearchOrder;
  /**
   * Search strictly after this position.
   */
  afterCursor?: EventCursor;
  /**
   * Search strictly before this position.
   */
  beforeCursor?: EventCursor;
  /**
   * The most hits to answer.
   */
  limit?: number;
}
/**
 * One row holding a match: where it is in the session, and the line the match sits in. Its
 * ranges run in order, never overlap, and sit inside the snippet, counted in UTF-16 units.
 */
export interface TranscriptSearchHit {
  /**
   * The row.
   */
  rowId: string;
  /**
   * The row's position, which a `transcript.read` around it loads from.
   */
  cursor: EventCursor;
  /**
   * The line the match sits in.
   */
  snippet: string;
  /**
   * The matched stretches to mark.
   *
   * @minItems 1
   */
  matchRanges: [SearchMatchRange, ...SearchMatchRange[]];
}
