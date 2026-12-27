// Main's relay between the page's file tokens and the paths the daemon reads. A verb that acts on
// a picked, dropped or pasted file takes the file's token from the page, and main puts the path
// the token stands for in its place on the way to the daemon; anything else in that member, a raw
// path above all, is refused before anything is sent. A reply that offers a path to open has a
// token minted for each such path, which `native.openInEditor` and `native.revealInFileExplorer`
// take, so the page shows a path as text and never holds one as a capability. A session event
// that offers a path to open, as a provider's notice that it ignored a settings file, has its
// token minted the same way, on its live frame or the page that replays it.
//
// Where each verb carries a path is named here once, by the contract's member names: a member is
// a key, and `*` is each element of a list. The client helper asks main for these swaps only on
// the verbs `FILE_PATH_METHODS` names, so a window call that carries no path never reaches main,
// and for a mint on a frame or page only where `mayOfferPathsToOpen` finds one may sit.

import type { RepoMountReadResponse } from "@ai-sidekicks/contracts/repo/folders";
import type { ReviewFileOffer, ReviewFileOrigin } from "@ai-sidekicks/contracts/repo/git-reads";
import { GIT_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/git/methods";
import type { GitDiffPageResponse } from "@ai-sidekicks/contracts/git/local";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import nodePath from "node:path";

import { AGENT_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/agent/methods";
import { ARTIFACT_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/artifacts/methods";
import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import { PLUGIN_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/plugin";
import { PROVIDER_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/provider/settings";
import { QUESTION_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/question";
import { REPO_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/repo/methods";
import { SESSION_DIRECTORY_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/directory";
import { SESSION_DRAFT_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/draft";
import {
  SESSION_INSPECTOR_METHOD_DESCRIPTORS,
  type SessionMemoryEntry,
} from "@ai-sidekicks/contracts/session/inspector";
import { SKILL_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/skill";
import { TRANSCRIPT_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/transcript/methods";
import { WORKFLOW_DEFINITION_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { WORKFLOW_RUN_CONTROL_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/workflow/run/control";
import { WORKFLOW_STEP_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/workflow/run/step/methods";

import type { FilePathRef } from "#shared/preload-api.js";

import { isPlainObject } from "../../services/plain-object.js";

import {
  artifactSelection,
  type FilePathPurpose,
  type FilePathRefOwner,
  type FilePathRefs,
} from "./refs.js";

/** Where one path sits in a request or a reply: keys from the root, `*` for each list element. */
type PathLocation = readonly string[];

/** One request member that holds a file, and the purpose its token must have been minted for. */
interface RequestPathMember {
  readonly location: PathLocation;
  readonly purpose: FilePathPurpose | typeof artifactSelection;
}

/** The verb that stages files for the next message, which the service copies into its store. */
const ATTACHMENT_ADD_METHOD = SESSION_DRAFT_METHOD_DESCRIPTORS["session.attachment.add"].method;

// Moving a mount and attaching a different repository can use the same folder pick.
const MOUNT_FOLDER: readonly RequestPathMember[] = [{ location: ["localPath"], purpose: "folder" }];
const EXPORT_FILE: PathLocation = ["filePath"];
const DEFINITION_FOLDER: readonly RequestPathMember[] = [
  { location: ["folder"], purpose: "folder" },
];
const FORM_READ = WORKFLOW_STEP_METHOD_DESCRIPTORS["workflow.humanForm.read"].method;
const FORM_FOLDERS: readonly RequestPathMember[] = [
  { location: ["paths", "*", "path"], purpose: "folder" },
];
const FILE_READ = REPO_METHOD_DESCRIPTORS["project.file.read"].method;
const PATH_RESOLVE = TRANSCRIPT_METHOD_DESCRIPTORS["transcript.path.resolve"].method;
const DIFF_PAGE = GIT_METHOD_DESCRIPTORS["git.diff.page"].method;
const MOUNT_READ = REPO_METHOD_DESCRIPTORS["repoMount.read"].method;
const WORKSPACE_LIST = REPO_METHOD_DESCRIPTORS["workspace.list"].method;
const MEMORY_READ = SESSION_INSPECTOR_METHOD_DESCRIPTORS["session.memory.read"].method;
const CLONE_PREVIEW = REPO_METHOD_DESCRIPTORS["project.clone.folder.read"].method;
const CLONE_START = REPO_METHOD_DESCRIPTORS["project.clone.start"].method;

/**
 * The request members that hold a file or folder the person picked, dropped or pasted, by verb.
 */
const REQUEST_PATH_MEMBERS: ReadonlyMap<string, readonly RequestPathMember[]> = new Map([
  [
    WORKFLOW_DEFINITION_METHOD_DESCRIPTORS["workflow.definition.import"].method,
    [{ location: ["filePath"], purpose: "import" }],
  ],
  [
    WORKFLOW_DEFINITION_METHOD_DESCRIPTORS["workflow.definition.export"].method,
    [{ location: EXPORT_FILE, purpose: "export" }],
  ],
  [
    ARTIFACT_METHOD_DESCRIPTORS["artifact.export"].method,
    [{ location: EXPORT_FILE, purpose: artifactSelection }],
  ],
  // A human form's `path` field, answered with a folder picked by the platform's chooser.
  [WORKFLOW_STEP_METHOD_DESCRIPTORS["workflow.humanForm.submit"].method, FORM_FOLDERS],
  [WORKFLOW_STEP_METHOD_DESCRIPTORS["workflow.humanForm.draft.update"].method, FORM_FOLDERS],
  // A staged file: picked, dropped or pasted into the composer.
  [
    SESSION_DRAFT_METHOD_DESCRIPTORS["session.attachment.preview"].method,
    [{ location: ["path"], purpose: "attach" }],
  ],
  [ATTACHMENT_ADD_METHOD, [{ location: ["items", "*", "path"], purpose: "attach" }]],
  [REPO_METHOD_DESCRIPTORS["repoMount.attach"].method, MOUNT_FOLDER],
  [REPO_METHOD_DESCRIPTORS["repoMount.move"].method, MOUNT_FOLDER],
  [
    SKILL_METHOD_DESCRIPTORS["skill.record.reattach"].method,
    [{ location: ["folderPath"], purpose: "folder" }],
  ],
  [
    PLUGIN_METHOD_DESCRIPTORS["plugin.marketplace.add"].method,
    [{ location: ["source", "folderPath"], purpose: "folder" }],
  ],
  [
    AGENT_METHOD_DESCRIPTORS["agent.definition.import"].method,
    [{ location: ["request", "folder"], purpose: "folder" }],
  ],
  [AGENT_METHOD_DESCRIPTORS["agent.definition.export"].method, DEFINITION_FOLDER],
  [
    AGENT_METHOD_DESCRIPTORS["agent.definition.update"].method,
    [{ location: ["request", "reattachFilePath"], purpose: "import" }],
  ],
  [CLONE_PREVIEW, [{ location: ["parentFolder"], purpose: "folder" }]],
  [CLONE_START, [{ location: ["parentFolder"], purpose: "clone" }]],
  // A question card's path page, answered with a folder picked by the platform's chooser; a tool
  // server's form closed unanswered carries no answers and crosses as sent.
  [
    QUESTION_METHOD_DESCRIPTORS["question.resolve"].method,
    [{ location: ["answers", "*", "path"], purpose: "folder" }],
  ],
]);

/** The reply members that grant a path for one operation, by verb. */
const REPLY_PATH_LOCATIONS: ReadonlyMap<string, readonly PathLocation[]> = new Map([
  [CLONE_PREVIEW, [["folder"]]],
  [MOUNT_READ, [["canonicalRoot"]]],
  [WORKSPACE_LIST, [["workspaces", "*", "fsRoot"]]],
  [DIFF_PAGE, [["openFile"]]],
  [FILE_READ, [["openFile"]]],
  [PATH_RESOLVE, [["paths", "*", "file", "openFile"]]],
  [
    PROVIDER_METHOD_DESCRIPTORS["provider.standingRule.list"].method,
    [["ignored", "*", "openPath"]],
  ],
  [
    PROVIDER_METHOD_DESCRIPTORS["provider.protectedPath.list"].method,
    [["ignored", "*", "openPath"]],
  ],
  [FORM_READ, [["draft", "paths", "*", "path"]]],
  [MEMORY_READ, [["entries", "*"]]],
  [
    SESSION_INSPECTOR_METHOD_DESCRIPTORS["session.hook.list"].method,
    [
      ["folders", "*", "hooks", "*", "sourcePath"],
      ["hooks", "*", "sourcePath"],
    ],
  ],
]);

/** The stream whose frames carry the session's events, each change's `event` one of them. */
const SESSION_EVENT_SUBSCRIBE_METHOD =
  SESSION_DIRECTORY_METHOD_DESCRIPTORS["session.event.subscribe"].method;

// The stream wraps events in changes. A page carries those same events as rows.
const EVENT_LOCATIONS: ReadonlyMap<string, PathLocation> = new Map([
  [SESSION_EVENT_SUBSCRIBE_METHOD, ["changes", "*", "event"]],
  [TRANSCRIPT_METHOD_DESCRIPTORS["transcript.read"].method, ["entries", "*"]],
  [TRANSCRIPT_METHOD_DESCRIPTORS["transcript.childRun.expand"].method, ["entries", "*"]],
]);

const NOTICE = "session.notice.posted" satisfies SessionEventType;
const SETTINGS_IGNORED = "settingsIgnored";

const TRIGGER_INPUTS: ReadonlySet<string> = new Set([
  WORKFLOW_RUN_CONTROL_METHOD_DESCRIPTORS["workflow.run.start"].method,
  WORKFLOW_RUN_CONTROL_METHOD_DESCRIPTORS["workflow.node.execute"].method,
]);

/** Verbs needing a request swap. Comparison pages only offer paths on a file reply. */
export const FILE_PATH_METHODS: ReadonlySet<string> = new Set([
  ...TRIGGER_INPUTS,
  ...REQUEST_PATH_MEMBERS.keys(),
  ...Array.from(REPLY_PATH_LOCATIONS.keys()).filter((method) => method !== DIFF_PAGE),
]);

/**
 * Whether main reads `method`'s reply: to mint tokens for the paths it offers, or to remove the
 * pasted pictures the service copied.
 */
export function readsReplyPaths(method: string): boolean {
  return REPLY_PATH_LOCATIONS.has(method) || method === ATTACHMENT_ADD_METHOD;
}

/** Skip parsing a frame or page unless it could hold a settings notice or file offer. */
export function mayOfferPathsToOpen(method: string, json: string): boolean {
  if (method === DIFF_PAGE) return json.includes('"openFile"');
  return (
    EVENT_LOCATIONS.has(method) &&
    json.includes(`"${NOTICE}"`) &&
    json.includes(`"${SETTINGS_IGNORED}"`)
  );
}

/** Leave patch bodies and source lines in the helper. Main needs only offers and their origin. */
export function replyFileOffers(method: string, value: unknown): unknown {
  if (method === FILE_READ) {
    return isPlainObject(value)
      ? { openFile: value["openFile"], checkout: value["checkout"] }
      : undefined;
  }
  return value;
}

/** Keep transcript bodies and comparison pages out of the helper's mint request to main. */
export function eventFileOffers(method: string, value: unknown): unknown {
  if (method === DIFF_PAGE) {
    const diff = value as GitDiffPageResponse;
    return diff.kind === "editor" ? diff : undefined;
  }
  const entries = Array.from(settingsNotices(method, value));
  return method === SESSION_EVENT_SUBSCRIBE_METHOD
    ? { changes: entries.map((event) => ({ event })) }
    : { entries };
}

/**
 * `params` with each token `method` takes in place of a path swapped for the path, for a page
 * that holds those tokens. A member absent from `params` is left for the contract to judge. Throws
 * a `TypeError` for a value in a path member that is not a token `owner` holds for that member's
 * purpose, a raw path included.
 */
export function swapTokensForPaths(
  filePathRefs: FilePathRefs,
  owner: FilePathRefOwner,
  method: string,
  params: unknown,
): unknown {
  // Trigger inputs have user-defined names. Only a chooser answer carries a folder token.
  if (TRIGGER_INPUTS.has(method)) {
    return replaceAt(params, ["input", "*", "json"], (answers) => {
      if (!isPlainObject(answers)) return answers;
      return Object.fromEntries(
        Object.entries(answers).map(([name, answer]) => [
          name,
          isPlainObject(answer) && Object.hasOwn(answer, "workflowFolderRef")
            ? filePathRefs.requirePath(owner, answer["workflowFolderRef"], "folder")
            : answer,
        ]),
      );
    });
  }
  let swapped = params;
  for (const { location, purpose } of REQUEST_PATH_MEMBERS.get(method) ?? []) {
    const expected = typeof purpose === "function" ? purpose(params) : purpose;
    swapped = replaceAt(swapped, location, (ref) => filePathRefs.requirePath(owner, ref, expected));
  }
  return swapped;
}

/**
 * A token per absolute path offered by a reply or stream frame. A clone preview grants a
 * parent folder for cloning, a saved pick grants a folder, and other offers grant a file to open.
 */
export function mintTokensForPaths(
  filePathRefs: FilePathRefs,
  owner: FilePathRefOwner,
  method: string,
  value: unknown,
  params?: unknown,
): Readonly<Record<string, FilePathRef>> {
  const sessionId = isPlainObject(params)
    ? (params["sessionId"] as SessionId | undefined)
    : undefined;
  const mount = method === MOUNT_READ ? (value as RepoMountReadResponse) : undefined;
  const location = typeof mount?.place === "object" ? mount.place : sessionId;
  const refsByPath = new Map<string, FilePathRef>();
  const needsOrigin = method === DIFF_PAGE || method === FILE_READ || method === PATH_RESOLVE;
  const checkout = needsOrigin
    ? (value as Pick<ReviewFileOrigin, "checkout"> | undefined)?.checkout
    : undefined;
  for (const offer of offeredPaths(method, value)) {
    const memory = method === MEMORY_READ ? (offer as SessionMemoryEntry) : undefined;
    const folder = method === MOUNT_READ || method === WORKSPACE_LIST || memory?.kind === "folder";
    let path = method === MEMORY_READ ? memory?.path : offer;
    let review: ReviewFileOrigin | undefined;
    if (needsOrigin) {
      const file = offer as ReviewFileOffer | undefined;
      if (
        typeof sessionId !== "string" ||
        typeof checkout?.workspaceId !== "string" ||
        typeof checkout.version !== "string" ||
        typeof file?.version?.entry !== "string"
      ) {
        continue;
      }
      review = { checkout, version: file.version };
      path = file.path;
    }
    if (typeof path === "string" && isAbsolutePath(path) && !refsByPath.has(path)) {
      const purpose = method === CLONE_PREVIEW ? "clone" : method === FORM_READ ? "folder" : "open";
      refsByPath.set(
        path,
        filePathRefs.mint(
          owner,
          purpose,
          path,
          purpose === "open" ? location : undefined,
          folder ? "folder" : review,
          method === DIFF_PAGE ? "press" : "path",
        ),
      );
    }
  }
  return Object.fromEntries(refsByPath);
}

/** The local files this staging reply confirms the service copied. Other methods return no paths. */
export function copiedFilePaths(method: string, sent: unknown, value: unknown): readonly string[] {
  if (method !== ATTACHMENT_ADD_METHOD) {
    return [];
  }
  const stagedIds = new Set(valuesAt(value, ["staged", "*", "clientStagingId"]));
  const copied: string[] = [];
  for (const item of valuesAt(sent, ["items", "*"])) {
    // Only the first item with an id was staged, even when that item was a resource.
    if (
      isPlainObject(item) &&
      stagedIds.delete(item["clientStagingId"]) &&
      item["kind"] === "file" &&
      typeof item["path"] === "string"
    ) {
      copied.push(item["path"]);
    }
  }
  return copied;
}

/** Every path offered by this reply or stream frame. */
function* offeredPaths(method: string, value: unknown): Generator<unknown> {
  for (const location of REPLY_PATH_LOCATIONS.get(method) ?? []) {
    yield* valuesAt(value, location);
  }
  for (const notice of settingsNotices(method, value)) {
    yield notice.payload["file"];
  }
}

function* settingsNotices(
  method: string,
  value: unknown,
): Generator<{ type: typeof NOTICE; payload: Record<string, unknown> }> {
  const location = EVENT_LOCATIONS.get(method);
  if (location === undefined) {
    return;
  }
  for (const event of valuesAt(value, location)) {
    if (isPlainObject(event) && event["type"] === NOTICE) {
      const payload = event["payload"];
      if (isPlainObject(payload) && payload["kind"] === SETTINGS_IGNORED) {
        yield { type: NOTICE, payload };
      }
    }
  }
}

/** `value` with what sits at `location` replaced by `replace`'s answer; a copy where it changed. */
function replaceAt(
  value: unknown,
  location: PathLocation,
  replace: (found: unknown) => unknown,
): unknown {
  const [key, ...rest] = location;
  if (key === undefined) {
    return replace(value);
  }
  if (key === "*") {
    return Array.isArray(value) ? value.map((element) => replaceAt(element, rest, replace)) : value;
  }
  // An optional member left out, or sent as `undefined`, holds nothing to swap.
  if (!isPlainObject(value) || value[key] === undefined) {
    return value;
  }
  return { ...value, [key]: replaceAt(value[key], rest, replace) };
}

/** Every value at `location` in `value`, read in place. */
function* valuesAt(value: unknown, location: PathLocation): Generator<unknown> {
  const [key, ...rest] = location;
  if (key === undefined) {
    yield value;
    return;
  }
  if (key === "*") {
    if (Array.isArray(value)) {
      for (const element of value) {
        yield* valuesAt(element, rest);
      }
    }
    return;
  }
  if (isPlainObject(value) && Object.hasOwn(value, key)) {
    yield* valuesAt(value[key], rest);
  }
}

// The daemon answers with paths on its own machine, a POSIX one or, on Windows, a Windows one.
function isAbsolutePath(path: string): boolean {
  return nodePath.posix.isAbsolute(path) || nodePath.win32.isAbsolute(path);
}
