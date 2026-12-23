import { createScanner } from "jsonc-parser";
import { PackedText } from "#renderer/lib/text/packed.js";
import type { PublishedText } from "#renderer/lib/text/published.js";

// Leave an opening Markdown link or footnote alone. A data document starts at character zero.
const DATA_OPENING = /^(?:\{\s*(?:"|\}|$)|\[\s*(?:[[\]{"0-9-]|true|false|null|$))/u;

/**
 * Present a leading JSON document as one code block while it arrives. The JSON scanner keeps the
 * spelling of each token, including large numbers and repeated keys. Copy still reads the source.
 */
export class JsonReply {
  #source: PublishedText | undefined;
  #revision = 0;
  #length = 0;
  #unfinished: number | undefined;
  #document: PackedText | undefined;
  #depth = 0;
  #previous = "";
  #hasEnded = false;

  /** Reopen only a token split by two frames. Text after the closing delimiter is ordinary prose. */
  public read(source: PublishedText): PublishedText {
    if (source !== this.#source || !source.keepsPrefix(this.#revision, this.#length)) {
      this.#source = source;
      this.#length = 0;
      this.#unfinished = undefined;
      this.#document = undefined;
      this.#depth = 0;
      this.#previous = "";
      this.#hasEnded = false;
    }
    if (this.#length === source.length) return this.#document ?? source;
    const start = this.#unfinished ?? this.#length;
    const previousLength = this.#length;
    this.#revision = source.revision;
    this.#length = source.length;
    if (previousLength === 0 && DATA_OPENING.test(source.slice(0, 64))) {
      this.#document = new PackedText();
      this.#document.append("```json\n");
    }
    const document = this.#document;
    if (document === undefined) return source;
    if (this.#hasEnded) {
      document.append(source.slice(previousLength));
      return document;
    }
    const input = source.slice(start);
    const scanner = createScanner(input);
    this.#unfinished = undefined;
    const output: string[] = [];
    while (scanner.getPosition() < input.length) {
      scanner.scan();
      const offset = scanner.getTokenOffset();
      const token = input.slice(offset, scanner.getPosition());
      if (token.trim() === "") continue;
      if (scanner.getTokenError() && scanner.getPosition() === input.length) {
        this.#unfinished = start + offset;
      }
      if (offset + start < previousLength) {
        output.push(token.slice(previousLength - start - offset));
        continue;
      }
      const opening = token === "{" || token === "[";
      const closing = token === "}" || token === "]";
      const afterOpen = this.#previous === "{" || this.#previous === "[";
      if (closing) this.#depth -= 1;
      if (closing ? !afterOpen : afterOpen || this.#previous === ",") {
        // Bound the added whitespace even on arbitrarily deep machine output.
        output.push("\n", "  ".repeat(Math.min(this.#depth, 32)));
      } else if (this.#previous === ":") {
        output.push(" ");
      }
      output.push(token);
      this.#previous = token.charAt(0);
      if (opening) this.#depth += 1;
      if (this.#depth === 0) {
        this.#hasEnded = true;
        output.push("\n```\n\n", input.slice(scanner.getPosition()));
        break;
      }
    }
    document.append(output.join(""));
    return document;
  }
}
