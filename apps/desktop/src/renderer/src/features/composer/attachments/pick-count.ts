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
  #attached = 0;
  #offered: number;

  public constructor(files: readonly PickedFile[], refused: number) {
    this.#offered = refused;
    for (const file of files) this.#prepared.set(file.clientStagingId, false);
  }

  /** Covering a prepared image gives the same chip a new staging ID. */
  public prepared(id: string, replacement = id): void {
    if (this.#prepared.delete(id)) this.#prepared.set(replacement, true);
  }

  public discard(id: string): void {
    this.#prepared.delete(id);
  }

  /** A resource can return several parts, each with its own outcome. */
  public settled(id: string, attached: number, offered: number): void {
    if (!this.#prepared.delete(id)) return;
    this.#attached += attached;
    this.#offered += offered;
  }

  public count(pending: readonly PickedFile[]): PickCount | undefined {
    let prepared = 0;
    for (const file of pending) {
      if (this.#prepared.get(file.clientStagingId)) prepared++;
    }
    // A missing chip may still belong to a pressed row. Only count it on its own line.
    if (prepared !== this.#prepared.size) return undefined;
    const attached = this.#attached + prepared;
    const offered = this.#offered + prepared;
    return offered > 1 && attached < offered ? { attached, offered } : undefined;
  }
}

interface PickedFile {
  readonly clientStagingId: string;
}
