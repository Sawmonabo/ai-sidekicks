import { JsonRpcErrorCode } from "@ai-sidekicks/contracts/jsonrpc/error-code";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";
import {
  TERMINAL_METHOD_DESCRIPTORS,
  TERMINAL_OUTPUT_SUBSCRIPTION_NOT_FOUND_CODE,
  TERMINAL_PASTE_ENDED_CODE,
  TERMINAL_PASTE_INTERRUPTED_CODE,
  TERMINAL_SIGNAL_KEYS,
  TERMINAL_WRITE_MAX_BYTES,
  TERMINAL_WRITES_WAITING_LIMIT,
  TERMINAL_WRITES_WAITING_PER_SHELL,
  type TerminalOutputSubscribeRequest,
  type TerminalWriteRequest,
  type TerminalWriteResponse,
} from "@ai-sidekicks/contracts/terminal";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import type { ShellInput, ShellWriteAnswer, UnsentShellWrite } from "#shared/preload-api.js";
import { LostCall, type Connection } from "./connection.js";

/** Each output acknowledgment can bind only its own pane to that specific shell
 * and initialized link. Other panes on the same shell share the write window. */
export class ShellInputs {
  readonly #outputs = new Map<SubscriptionId, Output>();
  readonly #queues = new Map<string, ShellQueue>();

  public bind(
    connection: Connection,
    id: SubscriptionId,
    request: TerminalOutputSubscribeRequest,
  ): () => void {
    const { sessionId, terminalId } = request;
    const key = JSON.stringify([sessionId, terminalId]);
    let queue = this.#queues.get(key);
    if (!queue) {
      queue = new ShellQueue(() => this.#queues.delete(key));
      this.#queues.set(key, queue);
    }
    const output: Output = {
      connection,
      queue,
      target: { sessionId, terminalId, outputSubscriptionId: id },
    };
    this.#outputs.set(id, output);
    queue.attach(output);
    return () => {
      if (this.#outputs.get(id) !== output) return;
      this.#outputs.delete(id);
      output.queue.detach(output);
    };
  }

  public open(id: SubscriptionId, answer: (event: ShellWriteAnswer) => void): ShellInput {
    const output = this.#outputs.get(id);
    if (!output || output.pane) throw new LostCall(undefined);
    const pane: Pane = {
      output,
      answer,
      sent: 0,
      taken: false,
      closing: false,
      latest: 0,
      unsent: [],
    };
    output.pane = pane;
    return {
      typeKeys: (data) => output.queue.keys(pane, data),
      pasteText: (text) => output.queue.paste(pane, text),
      resubmit: (writes) => output.queue.resubmit(pane, writes),
      close: () => output.queue.close(pane),
    };
  }
}

interface Output {
  readonly connection: Connection;
  readonly queue: ShellQueue;
  readonly target: Pick<TerminalWriteRequest, "sessionId" | "terminalId" | "outputSubscriptionId">;
  pane?: Pane;
}

interface Pane {
  readonly output: Output;
  readonly answer: (event: ShellWriteAnswer) => void;
  readonly unsent: Queued[];
  closing: boolean;
  sent: number;
  taken: boolean;
  latest: number;
}

interface Queued {
  readonly pane: Pane;
  readonly write: UnsentShellWrite;
  readonly order: number;
  signal: boolean;
}

class ShellQueue {
  readonly #outputs = new Set<Output>();
  readonly #closing = new Set<Pane>();
  readonly #idle: () => void;
  #queue: Queued[] = [];
  #order = 0;
  #sequence = 0;
  #waiting = 0;
  #checking = false;
  #resuming: string | undefined;

  constructor(idle: () => void) {
    this.#idle = idle;
  }

  public attach(output: Output): void {
    this.#outputs.add(output);
  }

  public detach(output: Output): void {
    if (output.pane) this.close(output.pane);
    this.#outputs.delete(output);
    this.#release();
  }

  public keys(pane: Pane, data: string): void {
    if (pane.closing) return;
    let start = 0;
    for (let index = 0; index < data.length; index++) {
      if (TERMINAL_SIGNAL_KEYS.some((key) => key === data[index])) {
        this.#append(pane, data.slice(start, index));
        this.#queue.push(this.#entry(pane, { data: data[index]! }, true));
        start = index + 1;
      }
    }
    this.#append(pane, data.slice(start));
    this.#pump();
  }

  public paste(pane: Pane, text: string): void {
    if (pane.closing || !text) return;
    const pasteId = crypto.randomUUID();
    let partIndex = 0;
    for (const data of parts(text)) {
      text = text.slice(data.length);
      this.#queue.push(
        this.#entry(pane, { data, paste: { pasteId, partIndex: partIndex++, isLastPart: !text } }),
      );
    }
    this.#pump();
  }

  public resubmit(pane: Pane, writes: readonly UnsentShellWrite[]): void {
    if (pane.closing) return;
    const first = writes[0]?.paste;
    const continuation = first && first.partIndex > 0 ? first.pasteId : undefined;
    let resumed = 0;
    for (const write of writes) {
      if (continuation && write.paste?.pasteId === continuation)
        this.#queue.splice(resumed++, 0, this.#entry(pane, write));
      else
        this.#queue.push(
          this.#entry(
            pane,
            write,
            !write.paste && TERMINAL_SIGNAL_KEYS.some((key) => key === write.data),
          ),
        );
    }
    if (this.#resuming === continuation) this.#resuming = undefined;
    this.#pump();
  }

  public close(pane: Pane): void {
    if (pane.closing) return;
    pane.closing = true;
    this.#closing.add(pane);
    this.#pump();
  }

  #entry(pane: Pane, write: UnsentShellWrite, signal = false): Queued {
    return { pane, write, order: ++this.#order, signal };
  }

  #append(pane: Pane, text: string): void {
    for (const data of parts(text)) this.#queue.push(this.#entry(pane, { data }));
  }

  #pump(): void {
    if (this.#checking) return;
    for (const pane of this.#closing) {
      this.#queue = this.#queue.filter((item) => {
        if (item.pane !== pane) return true;
        pane.unsent.push(item);
        return false;
      });
      if (pane.sent) continue;
      this.#closing.delete(pane);
      if (pane.unsent.length) {
        const writes = pane.unsent.sort((a, b) => a.order - b.order).map((item) => item.write);
        const paste = writes[0]?.paste;
        if (paste && paste.partIndex > 0) this.#resuming ??= paste.pasteId;
        pane.answer({ kind: "unsent", input: { kind: "queued", writes } });
      }
      pane.answer({ kind: "closed" });
    }
    while (this.#queue.length && !this.#checking) {
      const key = this.#queue.find((item) => item.signal);
      const limit = key
        ? TERMINAL_WRITES_WAITING_LIMIT
        : TERMINAL_WRITES_WAITING_PER_SHELL - Number(!!this.#resuming);
      if (this.#waiting >= limit) break;
      if (key && (this.#queue[0]!.write.paste || this.#resuming)) {
        this.#checking = true;
        this.#send(key, true);
      } else this.#send(this.#queue.shift()!, false);
    }
    this.#release();
  }

  #release(): void {
    if (!this.#outputs.size && !this.#waiting && !this.#queue.length) this.#idle();
  }

  #send(item: Queued, interrupt: boolean): void {
    const { pane, write } = item;
    const { connection, target } = pane.output;
    const { data, paste } = write;
    const params: TerminalWriteRequest = interrupt
      ? { ...target, kind: "interrupt", key: data.charCodeAt(0) }
      : paste
        ? { ...target, kind: "paste", data, ...paste }
        : { ...target, kind: "keys", data };
    const sequence = ++this.#sequence;
    pane.sent++;
    this.#waiting++;
    const complete = (response: TerminalWriteResponse | undefined, failure?: unknown): void => {
      this.#waiting--;
      pane.sent--;
      const refusal =
        failure && !(failure instanceof Error) ? (failure as JsonRpcError) : undefined;
      const reason = refusal?.data?.type;
      const stale =
        reason === TERMINAL_OUTPUT_SUBSCRIPTION_NOT_FOUND_CODE ||
        (failure instanceof LostCall && failure.sentAt === undefined);
      if (interrupt) {
        this.#checking = false;
        const index = this.#queue.indexOf(item);
        if (response === "inOrder" || stale) item.signal = false;
        else if (refusal) this.#queue.splice(index, 1);
        else {
          // A lost answer could have canceled this line. Never replay it.
          this.#queue.splice(0, index + 1);
          this.#resuming = undefined;
        }
      } else if (stale) pane.unsent.push(item);
      else if (
        paste &&
        (reason === TERMINAL_PASTE_ENDED_CODE || reason === TERMINAL_PASTE_INTERRUPTED_CODE)
      ) {
        this.#queue = this.#queue.filter((next) => next.write.paste?.pasteId !== paste.pasteId);
        if (this.#resuming === paste.pasteId) this.#resuming = undefined;
      }
      if (!stale && response !== "inOrder" && sequence > pane.latest) {
        pane.latest = sequence;
        if (failure) {
          pane.taken = false;
          pane.answer({
            kind: "refused",
            refusal: refusal ?? {
              code: JsonRpcErrorCode.InternalError,
              message: NOT_ANSWERING_MESSAGE,
            },
          });
        } else if (!pane.taken) {
          pane.taken = true;
          pane.answer({ kind: "taken" });
        }
      }
      this.#pump();
    };
    void connection
      .call<TerminalWriteResponse>(TERMINAL_METHOD_DESCRIPTORS["terminal.write"], params)
      .then(
        (result) => complete(result.value),
        (failure: unknown) => complete(undefined, failure),
      );
  }
}

/** Split by UTF-8 length without separating the halves of a character. */
function* parts(text: string): Generator<string> {
  if (text.length <= TERMINAL_WRITE_MAX_BYTES / 3) {
    if (text) yield text;
    return;
  }
  const encoder = new TextEncoder();
  const buffer = new Uint8Array(TERMINAL_WRITE_MAX_BYTES);
  while (text.length) {
    const { read } = encoder.encodeInto(text, buffer);
    yield text.slice(0, read);
    text = text.slice(read);
  }
}
