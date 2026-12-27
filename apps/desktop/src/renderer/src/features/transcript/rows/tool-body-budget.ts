import { ByteBoundedCache } from "#renderer/lib/byte-bounded-cache.js";
import type {
  ProjectedFullBody,
  ProjectedSessionEvent,
} from "#renderer/store/session/entities/vocabulary.js";
import { isToolBodyEvent } from "./kind.js";

/** A reference to the same sealed body the transcript window admits. */
export type OpenedToolBody = Extract<ProjectedFullBody, { status: "available" }>;

/**
 * The allowance for rows released while a person reads a transcript. All panes on
 * this bridge share it. A session can keep up to one quarter, or its equal share
 * when more than four sessions use the allowance. A pane's last release gives
 * everything back, including the session id.
 */
export class ToolBodyBudget {
  readonly #sessions = new Map<string, SessionBodies>();
  readonly #bytes: number;

  public constructor(physicalMemoryBytes: number) {
    this.#bytes = Math.min(
      64 * 1024 * 1024,
      Math.max(16 * 1024 * 1024, Math.floor(physicalMemoryBytes / 256)),
    );
  }

  /** Acquire on the first tool body read, never from render. */
  public acquire(sessionId: string, lifetime: AbortSignal): ByteBoundedCache<OpenedToolBody> {
    let session = this.#sessions.get(sessionId);
    if (session === undefined) {
      session = {
        readers: 0,
        bodies: new ByteBoundedCache<OpenedToolBody>(
          0,
          (content) => content.body.byteLength + (content.blockStarts?.byteLength ?? 0),
        ),
      };
      this.#sessions.set(sessionId, session);
      this.#resize();
    }
    session.readers++;
    lifetime.addEventListener(
      "abort",
      () => {
        if (--session.readers === 0) {
          session.bodies.clear();
          this.#sessions.delete(sessionId);
          this.#resize();
        }
      },
      { once: true },
    );
    return session.bodies;
  }

  #resize(): void {
    const share = Math.floor(this.#bytes / Math.max(4, this.#sessions.size));
    for (const session of this.#sessions.values()) session.bodies.resize(share);
  }
}

/** A replay can replace a row in the same position. Only the original event can use its body. */
export function toolBodyKey(event: ProjectedSessionEvent | undefined): string | undefined {
  if (event?.content?.status !== "large" || !isToolBodyEvent(event.kind)) return undefined;
  return JSON.stringify([
    event.id,
    event.cursor,
    event.sequence,
    event.kind,
    event.joinedThrough,
    event.content.contentLength,
  ]);
}

interface SessionBodies {
  readers: number;
  readonly bodies: ByteBoundedCache<OpenedToolBody>;
}
