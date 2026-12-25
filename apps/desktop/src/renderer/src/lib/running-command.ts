import { COMMAND_OUTPUT_TAIL_BYTES, type RunningCommand } from "@ai-sidekicks/contracts/command";

import type { Unsubscribe } from "#shared/preload-api.js";
import { Emitter } from "./emitter.js";
import { decodeTextPiece } from "./text/pieces.js";

const encoder = new TextEncoder();

/** A command's provider facts, its output and the refusal of its latest control. */
export interface LiveCommand {
  readonly command: RunningCommand;
  readonly tail: CommandTail;
  readonly failure?: string | undefined;
  readonly move: () => void;
  readonly stop: () => void;
  readonly write: (input: { text: string } | { endOfInput: true }) => void;
}

/** The live tail, shared by both copies of a command and bounded like the service's tail. */
export class CommandTail {
  #value = "";
  readonly #changes = new Emitter<void>("command output");

  public readonly subscribe = (listener: () => void): Unsubscribe =>
    this.#changes.subscribe(listener);
  public readonly snapshot = (): string => this.#value;

  /** Keep the last complete characters. A new subscription supplies a fresh tail. */
  public append(text: string): void {
    const joined = this.#value + text;
    const bytes = encoder.encode(joined);
    let start = bytes.length - COMMAND_OUTPUT_TAIL_BYTES;
    if (start <= 0) {
      this.#value = joined;
    } else {
      while ((bytes[start]! & 0xc0) === 0x80) start++;
      this.#value = decodeTextPiece(bytes.subarray(start));
    }
    this.#changes.emit();
  }
}
