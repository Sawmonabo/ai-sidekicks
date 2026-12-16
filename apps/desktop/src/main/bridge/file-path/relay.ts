// Main's relay between the page's file tokens and the paths the daemon reads. A verb that acts on
// a picked, dropped or pasted file takes the file's token from the page, and main puts the path
// the token stands for in its place on the way to the daemon; anything else in that member, a raw
// path above all, is refused before anything is sent. A reply that offers a path to open has a
// token minted for each such path, which `native.openInEditor` and `native.revealInFileExplorer`
// take, so the page shows a path as text and never holds one as a capability. A session event
// that offers a path to open, as a provider's notice that it ignored a settings file, has its
// token minted the same way, on the frame of the session's event stream that carries it.
//
// Where each verb carries a path is named here once, by the contract's member names: a member is
// a key, and `*` is each element of a list. The client helper asks main for these swaps only on
// the verbs `FILE_PATH_METHODS` names, so a window call that carries no path never reaches main,
// and for a mint on a stream frame only where `mayOfferPathsToOpen` finds one may sit.

import nodePath from "node:path";

import type { SessionEventType } from "@ai-sidekicks/contracts/event/registry";
import { QUESTION_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/question";
import { REPO_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/repo/methods";
import { SESSION_DIRECTORY_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/directory";
import { SESSION_DRAFT_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/draft";
import { SESSION_INSPECTOR_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/session/inspector";
import { WORKFLOW_STEP_METHOD_DESCRIPTORS } from "@ai-sidekicks/contracts/workflow/run/step/methods";

import type { FilePathRef } from "#shared/preload-api.js";

import { isPlainObject } from "../../services/plain-object.js";

import type { FilePathPurpose, FilePathRefOwner, FilePathRefs } from "./refs.js";

/** Where one path sits in a request or a reply: keys from the root, `*` for each list element. */
type PathLocation = readonly string[];

/** One request member that holds a file, and the purpose its token must have been minted for. */
interface RequestPathMember {
  readonly location: PathLocation;
  readonly purpose: FilePathPurpose;
}

/** The verb that stages files for the next message, which the service copies into its store. */
const ATTACHMENT_ADD_METHOD = SESSION_DRAFT_METHOD_DESCRIPTORS["session.attachment.add"].method;

// Moving a mount and attaching a different repository can use the same folder pick.
const MOUNT_FOLDER: readonly RequestPathMember[] = [{ location: ["localPath"], purpose: "folder" }];
// Preview and clone both use the chosen parent. Omission asks for the default folder.
const CLONE_PARENT: readonly RequestPathMember[] = [
  { location: ["parentFolder"], purpose: "folder" },
];

/**
 * The request members that hold a file or folder the person picked, dropped or pasted, by verb.
 * The import and export verbs join it as the app calls them.
 */
const REQUEST_PATH_MEMBERS: ReadonlyMap<string, readonly RequestPathMember[]> = new Map([
  // A human form's `path` field, answered with a folder picked by the platform's chooser.
  [
    WORKFLOW_STEP_METHOD_DESCRIPTORS["workflow.humanForm.submit"].method,
    [{ location: ["paths", "*", "path"], purpose: "folder" }],
  ],
  // A staged file: picked, dropped or pasted into the composer.
  [ATTACHMENT_ADD_METHOD, [{ location: ["items", "*", "path"], purpose: "attach" }]],
  [REPO_METHOD_DESCRIPTORS["repoMount.attach"].method, MOUNT_FOLDER],
  [REPO_METHOD_DESCRIPTORS["repoMount.move"].method, MOUNT_FOLDER],
  [REPO_METHOD_DESCRIPTORS["project.clone.folder.read"].method, CLONE_PARENT],
  [REPO_METHOD_DESCRIPTORS["project.clone.start"].method, CLONE_PARENT],
  // A question card's path page, answered with a folder picked by the platform's chooser; a tool
  // server's form closed unanswered carries no answers and crosses as sent.
  [
    QUESTION_METHOD_DESCRIPTORS["question.resolve"].method,
    [{ location: ["answers", "*", "path"], purpose: "folder" }],
  ],
]);

/** The reply members that hold a path the page offers to open, by verb. */
const REPLY_PATH_LOCATIONS: ReadonlyMap<string, readonly PathLocation[]> = new Map([
  [SESSION_INSPECTOR_METHOD_DESCRIPTORS["session.memory.read"].method, [["entries", "*", "path"]]],
]);

/** The stream whose frames carry the session's events, each change's `event` one of them. */
const SESSION_EVENT_SUBSCRIBE_METHOD =
  SESSION_DIRECTORY_METHOD_DESCRIPTORS["session.event.subscribe"].method;

/** The session events that offer a path to open, by type, and where in the payload it sits. */
const EVENT_PATH_LOCATIONS: ReadonlyMap<SessionEventType, readonly PathLocation[]> = new Map([
  // A provider's notice can offer the settings file it ignored.
  ["session.notice.posted", [["file"]]],
]);

/** Every verb whose request or reply carries a path main swaps or mints a token for. */
export const FILE_PATH_METHODS: ReadonlySet<string> = new Set([
  ...REQUEST_PATH_MEMBERS.keys(),
  ...REPLY_PATH_LOCATIONS.keys(),
]);

/**
 * Whether main reads `method`'s reply: to mint tokens for the paths it offers, or to remove the
 * pasted pictures the service copied.
 */
export function readsReplyPaths(method: string): boolean {
  return REPLY_PATH_LOCATIONS.has(method) || method === ATTACHMENT_ADD_METHOD;
}

/**
 * Whether a frame of the stream `method`, as the JSON text the daemon sent, may offer a path to
 * open, so the client helper asks main to mint its tokens. A screen over the text before anyone
 * parses it: a frame it passes that offers none costs one parse, and one it stops offers none.
 */
export function mayOfferPathsToOpen(method: string, json: string): boolean {
  if (method !== SESSION_EVENT_SUBSCRIBE_METHOD) {
    return false;
  }
  for (const type of EVENT_PATH_LOCATIONS.keys()) {
    if (json.includes(`"${type}"`)) {
      return true;
    }
  }
  return false;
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
  let swapped = params;
  for (const { location, purpose } of REQUEST_PATH_MEMBERS.get(method) ?? []) {
    swapped = replaceAt(swapped, location, (ref) => filePathRefs.requirePath(owner, ref, purpose));
  }
  return swapped;
}

/**
 * A token to open each absolute path `method`'s reply or stream frame `value` offers, minted for
 * `owner` and keyed by the path, so the page opens what it shows. A path that is not absolute is
 * shown and never opened: a program handed one could read it as an option. Empty for a verb whose
 * value offers none.
 */
export function mintTokensForPaths(
  filePathRefs: FilePathRefs,
  owner: FilePathRefOwner,
  method: string,
  value: unknown,
): Readonly<Record<string, FilePathRef>> {
  const refsByPath = new Map<string, FilePathRef>();
  for (const path of offeredPaths(method, value)) {
    if (typeof path === "string" && isAbsolutePath(path) && !refsByPath.has(path)) {
      refsByPath.set(path, filePathRefs.mint(owner, "open", path));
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

/** Every value `method`'s reply or stream frame `value` holds where it offers a path to open. */
function* offeredPaths(method: string, value: unknown): Generator<unknown> {
  for (const location of REPLY_PATH_LOCATIONS.get(method) ?? []) {
    yield* valuesAt(value, location);
  }
  if (method !== SESSION_EVENT_SUBSCRIBE_METHOD) {
    return;
  }
  for (const event of valuesAt(value, ["changes", "*", "event"])) {
    if (!isPlainObject(event) || typeof event["type"] !== "string") {
      continue;
    }
    // A type no entry names offers no path, so the lookup by an unchecked string is safe.
    const type = event["type"] as SessionEventType;
    for (const location of EVENT_PATH_LOCATIONS.get(type) ?? []) {
      yield* valuesAt(event["payload"], location);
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
