// Only a FilePathRef authorizes a native action. A path the renderer can display is not a grant.
// Tokens belong to one page and purpose. Navigation, reload and close drop the page's table.
// Review tokens additionally identify the checked file, checkout and any displayed commit.

import { randomUUID } from "node:crypto";

import type { WslPlace } from "@ai-sidekicks/contracts/place";
import type { ReviewFileOrigin } from "@ai-sidekicks/contracts/repo/git-reads";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { FilePathRef } from "#shared/preload-api.js";

/** The operation a token grants. A clone preview grants only a clone into that parent. */
export type FilePathPurpose = "attach" | "import" | "export" | "folder" | "clone" | "open";

interface FileLocation {
  readonly path: string;
  readonly folder: boolean;
  readonly review: ReviewFileOrigin | undefined;
  readonly location: SessionId | WslPlace | undefined;
}

/** An editor or file manager press, valid until the page leaves or another press takes over. */
export interface FileOpening extends FileLocation {
  assertCurrent(): void;
}

/**
 * The page a token was minted for: its id, whether it has gone, and a way to hear that it goes or
 * loads a new document.
 */
export interface FilePathRefOwner {
  readonly id: number;
  isDestroyed(): boolean;
  once(event: "destroyed", listener: () => void): unknown;
  on(event: "did-navigate", listener: () => void): unknown;
}

/** Main's table from the tokens it handed a page to the paths they stand for. */
export class FilePathRefs {
  readonly #pagesById = new Map<number, PageTokens>();

  /**
   * Reuse an identical offer. A refresh can overlap the version still on screen, and either
   * reply can arrive first. Keep both without rebinding either token. Older offers require a
   * reload, even if the same name returns. A closed page cannot receive a grant.
   */
  public mint(
    owner: FilePathRefOwner,
    purpose: FilePathPurpose,
    path: string,
    location?: SessionId | WslPlace,
    source?: ReviewFileOrigin | "folder",
    retention: "press" | "path" = "path",
  ): FilePathRef {
    if (owner.isDestroyed()) {
      throw new Error("The window asking for a file reference has closed.");
    }
    const page = this.#pageOf(owner);
    const folder = source === "folder";
    const review = folder ? undefined : source;
    const committed = review === undefined ? undefined : review.version.commit !== undefined;
    // A comparison requests its grant on a press. Keep the two overlapping
    // requests for the page, regardless of how many different paths were visited.
    const key =
      retention === "press"
        ? "press"
        : JSON.stringify([purpose, location, path, folder, committed]);
    const held = page.refsByMintKey.get(key) ?? [];
    const [current, previous] = held;
    const known = held.find((ref) => {
      const mint = page.mintsByRef.get(ref);
      return (
        mint?.path === path &&
        mint.purpose === purpose &&
        mint.folder === folder &&
        JSON.stringify(mint.location) === JSON.stringify(location) &&
        JSON.stringify(mint.review) === JSON.stringify(review)
      );
    });
    if (known !== undefined) {
      if (current !== undefined && known !== current) {
        page.refsByMintKey.set(key, [known, current]);
      }
      return known;
    }
    const ref = randomUUID() as FilePathRef;
    if (previous !== undefined) page.mintsByRef.delete(previous);
    page.refsByMintKey.set(key, current === undefined ? [ref] : [ref, current]);
    page.mintsByRef.set(ref, { purpose, path, folder, location, review });
    return ref;
  }

  /**
   * The path behind a token the page sent for `purpose`. Throws a `TypeError` for anything that is
   * not a token this page holds for that purpose, so a page can never name a path, reach another
   * page's file, or hand one verb a file picked for another.
   */
  public requirePath(owner: FilePathRefOwner, ref: unknown, purpose: FilePathPurpose): string {
    return this.#require(owner, ref, purpose).path;
  }

  /** Check the token before letting a press supersede an earlier open in this page. */
  public beginOpen(owner: FilePathRefOwner, ref: unknown): FileOpening {
    const mint = this.#require(owner, ref, "open");
    const page = this.#pageOf(owner);
    const press = Symbol();
    page.opening = press;
    return {
      ...mint,
      assertCurrent: () => {
        if (page.opening !== press || this.#require(owner, ref, "open") !== mint) {
          throw new Error("The request to open this file ended.");
        }
      },
    };
  }

  #require(owner: FilePathRefOwner, ref: unknown, purpose: FilePathPurpose) {
    const mint =
      typeof ref === "string" && !owner.isDestroyed()
        ? this.#pagesById.get(owner.id)?.mintsByRef.get(ref as FilePathRef)
        : undefined;
    if (mint === undefined || mint.purpose !== purpose) {
      throw new TypeError("That file reference is not one this window was given for this.");
    }
    return mint;
  }

  #pageOf(owner: FilePathRefOwner): PageTokens {
    const known = this.#pagesById.get(owner.id);
    if (known !== undefined) {
      return known;
    }
    const page: PageTokens = { refsByMintKey: new Map(), mintsByRef: new Map() };
    this.#pagesById.set(owner.id, page);
    owner.on("did-navigate", () => {
      page.refsByMintKey.clear();
      page.mintsByRef.clear();
    });
    owner.once("destroyed", () => {
      this.#pagesById.delete(owner.id);
    });
    return page;
  }
}

/** One page's tokens: each by what it was minted for, and what each stands for. */
interface PageTokens {
  opening?: symbol;
  readonly refsByMintKey: Map<string, readonly FilePathRef[]>;
  readonly mintsByRef: Map<FilePathRef, FileLocation & { readonly purpose: FilePathPurpose }>;
}
