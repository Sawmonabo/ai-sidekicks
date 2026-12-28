import type { ArtifactId } from "@ai-sidekicks/contracts/artifacts/id";

/** How many files of one pick of several were attached, while any of them was refused. */
export interface PickCount {
  readonly attached: number;
  readonly offered: number;
}

/**
 * Follow just the latest pick through a first send or a move into a session. A prepared
 * file stays on the line until its copy returns, when the actual result replaces it.
 */
export class LatestPick {
  readonly #prepared = new Map<string, boolean>();
  readonly #settled = new Set<ArtifactId>();
  #refused: number;

  public constructor(files: readonly PickedFile[], refused: number) {
    this.#refused = refused;
    for (const file of files) this.#prepared.set(file.clientStagingId, false);
  }

  /** Covering a prepared image gives the same chip a new staging ID. */
  public prepared(id: string, replacement: string = id): void {
    if (this.#prepared.delete(id)) this.#prepared.set(replacement, true);
  }

  public discard(id: string): void {
    this.#prepared.delete(id);
  }

  /** A failed part on a pressed row still belongs to its retry, even under a new ID. */
  public settled(
    id: string,
    parts: readonly ({ artifactId: ArtifactId } | PickedFile)[],
    offered: number = parts.length,
  ): void {
    if (!this.#prepared.delete(id)) return;
    for (const part of parts) {
      if ("artifactId" in part) this.#settled.add(part.artifactId);
      else this.#prepared.set(part.clientStagingId, false);
    }
    this.#refused += offered - parts.length;
  }

  /** Follow an already copied image through a cover, in either reply order. */
  public replace(previous: ArtifactId, replacement: ArtifactId): boolean {
    if (!this.#settled.delete(previous)) return false;
    this.#settled.add(replacement);
    return true;
  }

  public count(
    pending: readonly PickedFile[],
    visible: readonly ArtifactId[] = [],
  ): PickCount | undefined {
    if (this.#refused === 0) return undefined;
    let prepared = 0;
    for (const file of pending) {
      if (this.#prepared.get(file.clientStagingId)) prepared++;
    }
    // A missing chip may still belong to a pressed row. Only count it on its own line.
    if (prepared !== this.#prepared.size) return undefined;
    let attached = prepared;
    for (const id of visible) {
      if (this.#settled.has(id)) attached++;
    }
    const offered = this.#refused + attached;
    return offered > 1 ? { attached, offered } : undefined;
  }
}

interface PickedFile {
  readonly clientStagingId: string;
}
