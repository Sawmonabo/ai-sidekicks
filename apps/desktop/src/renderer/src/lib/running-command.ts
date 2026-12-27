import { COMMAND_OUTPUT_TAIL_BYTES, type RunningCommand } from "@ai-sidekicks/contracts/command";

import type { Unsubscribe } from "#shared/preload-api.js";
import { recordRejectedRequest } from "./diagnostic-capture/rejected-request-record.js";
import { Emitter } from "./emitter.js";
import { PackedText } from "./text/packed.js";
import type { StoredText } from "./text/published.js";
import { measureUtf8ByteLength } from "./text/utf8-byte-length.js";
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

/** Both copies of a command share its tail, including a full output the person opened. */
export class CommandTail {
  #text = new PackedText();
  #value: CommandOutput = {
    text: this.#text,
    endOffset: 0,
    fullOutputAvailable: true,
    reading: "rest",
  };
  #keeping = false;
  #selections = 0;
  #loading: AbortController | undefined;
  readonly #changes = new Emitter<void>("command output");

  public readonly subscribe = (listener: () => void): Unsubscribe =>
    this.#changes.subscribe(listener);
  public readonly snapshot = (): CommandOutput => this.#value;

  /** Keep earlier lines mounted while any pane selects them and the command still holds its prefix. */
  public readonly holdSelection = (): Unsubscribe => {
    this.#selections++;
    return () => {
      this.#selections--;
      if (this.#selections === 0 && this.#trim()) {
        this.#value = { ...this.#value, text: this.#text };
        this.#changes.emit();
      }
    };
  };

  /** Preserve the append-only handle between cuts. A gap starts a new tail. */
  public append(data: string, endOffset: number, fullOutputAvailable: boolean): void {
    if (this.#value.endOffset + measureUtf8ByteLength(data) !== endOffset) {
      this.#text = new PackedText();
      this.#keeping = false;
      this.#cancelRead();
    }
    if (!fullOutputAvailable) {
      this.#keeping = false;
      this.#cancelRead();
    }
    this.#text.append(data);
    if (!fullOutputAvailable || this.#selections === 0) this.#trim();
    this.#value = { ...this.#value, text: this.#text, endOffset, fullOutputAvailable };
    this.#changes.emit();
  }

  /** Keep the prefix across folds and scrolls, joining exactly what arrived during its read. */
  public open(read: (endOffset: number, signal: AbortSignal) => Promise<string>): void {
    const { endOffset, fullOutputAvailable } = this.#value;
    if (!fullOutputAvailable || this.#loading) return;
    this.#keeping = true;
    if (this.#text.byteLength === endOffset) return;
    const from = this.#text.length;
    const request = new AbortController();
    this.#loading = request;
    this.#value = { ...this.#value, reading: "reading" };
    this.#changes.emit();
    void read(endOffset, request.signal).then(
      (prefix) => {
        if (request !== this.#loading) return;
        this.#loading = undefined;
        const whole = new PackedText();
        whole.append(prefix);
        whole.append(this.#text.slice(from));
        this.#text = whole;
        this.#value = { ...this.#value, text: whole, reading: "rest" };
        this.#changes.emit();
      },
      (failure: unknown) => {
        if (request !== this.#loading) return;
        recordRejectedRequest("command output", "full-body-read-refused", failure);
        this.#keeping = false;
        this.#loading = undefined;
        this.#value = { ...this.#value, reading: "refused" };
        this.#changes.emit();
      },
    );
  }

  /** Stop the outstanding read when its command leaves the running set. */
  public dispose(): void {
    this.#cancelRead();
  }

  // Compact once per tail, never re-encode a whole tail for each printed byte.
  #trim(): boolean {
    if (this.#keeping || this.#loading || this.#text.byteLength <= 2 * COMMAND_OUTPUT_TAIL_BYTES)
      return false;
    const bytes = encoder.encode(this.#text.slice(this.#text.length - COMMAND_OUTPUT_TAIL_BYTES));
    let start = Math.max(0, bytes.length - COMMAND_OUTPUT_TAIL_BYTES);
    while ((bytes[start]! & 0xc0) === 0x80) start++;
    this.#text = new PackedText();
    this.#text.append(decodeTextPiece(bytes.subarray(start)));
    return true;
  }

  #cancelRead(): void {
    this.#loading?.abort();
    this.#loading = undefined;
    this.#value = { ...this.#value, reading: "rest" };
  }
}

/** One revision of a live command. Only a complete prefix can be opened or copied as a whole. */
interface CommandOutput {
  readonly text: StoredText;
  readonly endOffset: number;
  readonly fullOutputAvailable: boolean;
  readonly reading: "rest" | "reading" | "refused";
}
