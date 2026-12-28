// Generated from the Rust contracts by `pnpm --filter @ai-sidekicks/contracts generate`.
// Change the Rust source and regenerate; never edit this file.

// A session's tags as the person adds and removes them, and the tags in use that `Add tag` suggests.

import type { EmptyPayload } from "../method-descriptor.js";
import type { Tag, TagList } from "../tag.js";
import type { SessionId } from "./id.js";

/** Adding a tag would put the session's tags over the response byte limit. */
export const SESSION_TAG_LIMIT_REACHED_CODE = "session.tag.limitReached" as const;

/**
 * Adds a tag to a session or removes one. A tag is matched ignoring case and nests with `/`.
 */
export interface SessionTagRequest {
  /**
   * The session.
   */
  sessionId: SessionId;
  /**
   * The tag.
   */
  tag: Tag;
}
/**
 * Reads the next page of suggestions in case-fold order.
 */
export interface SessionTagListRequest {
  /**
   * The previous page's last tag. Omit on the first read.
   */
  afterTag?: Tag;
}
/**
 * A page of the tags in use across every session, which `Add tag` suggests.
 */
export interface SessionTagListResponse {
  /**
   * The tags.
   */
  tags: TagList;
  /**
   * Whether another tag followed this page when it was read.
   */
  hasMore: boolean;
}

/** The methods of {@link SESSION_TAG_METHOD_DESCRIPTORS}, each with its kind. */
export interface SessionTagMethodDescriptors {
  readonly "session.tag.add": {
    readonly method: "session.tag.add";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.tag.remove": {
    readonly method: "session.tag.remove";
    readonly procedureType: "mutation";
    readonly mutating: true;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
  readonly "session.tag.list": {
    readonly method: "session.tag.list";
    readonly procedureType: "query";
    readonly mutating: false;
    readonly keyed: false;
    readonly takesCallSlot: true;
  };
}
/** The params, result and emission types of each method of {@link SESSION_TAG_METHOD_DESCRIPTORS}. */
export interface SessionTagMethodTypes {
  readonly "session.tag.add": { readonly params: SessionTagRequest; readonly result: EmptyPayload };
  readonly "session.tag.remove": {
    readonly params: SessionTagRequest;
    readonly result: EmptyPayload;
  };
  readonly "session.tag.list": {
    readonly params: SessionTagListRequest;
    readonly result: SessionTagListResponse;
  };
}
/** The session tag methods' wire contract: name, procedure type and types. */
export const SESSION_TAG_METHOD_DESCRIPTORS: SessionTagMethodDescriptors =
  /* @__PURE__ */ Object.freeze({
    "session.tag.add": /* @__PURE__ */ Object.freeze({
      method: "session.tag.add",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.tag.remove": /* @__PURE__ */ Object.freeze({
      method: "session.tag.remove",
      procedureType: "mutation",
      mutating: true,
      keyed: false,
      takesCallSlot: true,
    }),
    "session.tag.list": /* @__PURE__ */ Object.freeze({
      method: "session.tag.list",
      procedureType: "query",
      mutating: false,
      keyed: false,
      takesCallSlot: true,
    }),
  });
