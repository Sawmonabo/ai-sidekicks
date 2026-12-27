// One shell's keystrokes and pastes on their way to it from the app, in the order they were typed
// and pasted. Each view holds a binding for its subscription, so a pane that closes and
// opens again on the shell types through the binding it left. Each goes through the input bound to
// the open output subscription. Every input the binding closes, for its stream's end, its pane's
// close or the end of a stream the binding opened, is waited on until it is told `closed`: the
// client helper hands back unsent what it still holds of it, and says the input is closed once its
// writes are answered, its shell ends or its connection does. While no subscription is bound, and
// while a closed input has not said so, what is typed waits here, so what comes back, even after
// the next subscription is bound, goes first, in the order it came, then what was typed since. A
// pane closed while something waits lets its stream go at once; once every closed input has said
// so, the binding opens the shell's stream in send-only mode and closes it after sending.
// A write refused while no pane follows is kept for the next pane that does. A shell found gone
// lets go of what waits, of the kept refusal and of what is still to come.

import { TERMINAL_WRITE_MAX_BYTES } from "@ai-sidekicks/contracts/terminal";
import { measureUtf8ByteLength } from "#renderer/lib/text/utf8-byte-length.js";
import type { RefusalCode } from "@ai-sidekicks/contracts/jsonrpc/refusal";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";

import type { ShellInput, UnsentShellInput, Unsubscribe } from "#shared/preload-api.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ShellInputListener } from "#renderer/services/daemon/terminal/input.js";
import type { ShellOutputDelivery } from "#renderer/services/daemon/terminal/output.js";

/** One shell's input from the app, opened anew through `openInput` for each subscription. */
export class ShellInputBinding {
  readonly #openInput: (
    outputSubscriptionId: SubscriptionId,
    listener: ShellInputListener,
  ) => ShellInput;
  readonly #followOutput: (onDelivery: (delivery: ShellOutputDelivery) => void) => Unsubscribe;
  readonly #onIdle: () => void;
  /** The open subscription's input, while one is bound. */
  #bound: OpenedInput | undefined;
  /** The inputs closed that may still hand something back, until each is told `closed`. */
  readonly #closing = new Set<OpenedInput["token"]>();
  /** Returned writes already accepted by the transport always precede new input. */
  readonly #returned: UnsentShellInput[] = [];
  readonly #held: UnsentShellInput[] = [];
  // Reserve at most one wire write for new input while the stream is unavailable.
  #remaining: number = TERMINAL_WRITE_MAX_BYTES;
  #blocked = false;
  #onBlocked: ((blocked: boolean) => void) | undefined;
  /** Whether a pane follows the shell's output. */
  #isFollowed = false;
  #isGone = false;
  /** Hears each write refused, and `undefined` once one is taken, while a pane follows. */
  #onRefusal: ((refusal: Refusal | undefined) => void) | undefined;
  /** The newest write refused while no pane followed, for the next pane that does. */
  #keptRefusal: Refusal | undefined;
  /** Closes the stream the binding opened to send what a closed pane left waiting. */
  #stopSending: Unsubscribe | undefined;

  /**
   * A binding that opens each input through `openInput`, opens a send-only stream
   * through `followOutput` when a closed pane left something waiting, and calls `onIdle`
   * each time no pane follows the shell and nothing waits.
   */
  public constructor(
    openInput: (outputSubscriptionId: SubscriptionId, listener: ShellInputListener) => ShellInput,
    followOutput: (onDelivery: (delivery: ShellOutputDelivery) => void) => Unsubscribe,
    onIdle: () => void,
  ) {
    this.#openInput = openInput;
    this.#followOutput = followOutput;
    this.#onIdle = onIdle;
  }

  /** A second pane needs its own output subscription and corresponding input. */
  public get isFollowed(): boolean {
    return this.#isFollowed;
  }

  /**
   * Whether no pane follows the shell and nothing waits to be sent, handed back, closed or shown.
   */
  public get isIdle(): boolean {
    return (
      !this.#isFollowed &&
      this.#stopSending === undefined &&
      this.#closing.size === 0 &&
      this.#returned.length === 0 &&
      this.#held.length === 0 &&
      this.#keptRefusal === undefined
    );
  }

  /**
   * A pane follows the shell's output, told each write refused through `onRefusal`, a write refused
   * while no pane followed first. A stream the binding opened to send what waited is let go, its
   * bound input closing as a stream's end closes it, and what waits goes on the pane's stream.
   */
  public follow(
    onRefusal: (refusal: Refusal | undefined) => void,
    onBlocked: (blocked: boolean) => void,
  ): void {
    this.#onBlocked = onBlocked;
    onBlocked(this.#blocked);
    this.#isFollowed = true;
    this.#onRefusal = onRefusal;
    const keptRefusal = this.#keptRefusal;
    if (keptRefusal !== undefined) {
      this.#keptRefusal = undefined;
      onRefusal(keptRefusal);
    }
    const stopSending = this.#stopSending;
    if (stopSending !== undefined) {
      this.#stopSending = undefined;
      this.bind(undefined);
      stopSending();
    }
  }

  /**
   * Close the input bound to the ended subscription, and bind later input to the open one, if any;
   * what waits goes once every closed input has handed back all it held.
   */
  public bind(outputSubscriptionId: SubscriptionId | undefined): void {
    const ended = this.#bound;
    if (ended !== undefined) {
      this.#bound = undefined;
      this.#closeInput(ended);
    }
    if (outputSubscriptionId === undefined || this.#isGone) {
      return;
    }
    const token = {};
    const input = this.#openInput(outputSubscriptionId, {
      onRefusal: (refusal) => {
        this.#hearRefusal(refusal);
      },
      onUnsent: (unsent) => {
        this.#takeBack(token, unsent);
      },
      onClosed: () => {
        if (this.#closing.delete(token)) {
          this.#flushHeld();
        } else if (this.#bound?.token === token) {
          // Told closed while bound, as a port that closes tells each input: it takes nothing more.
          this.#bound = undefined;
          this.#settle();
        }
      },
    });
    this.#bound = { token, input };
    this.#flushHeld();
  }

  /** Send what was typed, or hold it until it may go. */
  public type(data: string): void {
    this.#send({ kind: "keys", data });
  }

  /** Send one paste, or hold it until it may go. */
  public paste(text: string): void {
    this.#send({ kind: "paste", text });
  }

  /**
   * Let go of everything held, of the kept refusal, and of what closed inputs may still hand back,
   * for a shell that is gone; answers whether anything was held.
   */
  public dropHeld(): boolean {
    this.#isGone = true;
    const hadHeld = this.#held.length + this.#returned.length > 0;
    this.#held.length = 0;
    this.#returned.length = 0;
    this.#resumeInput();
    this.#keptRefusal = undefined;
    this.#closing.clear();
    this.#settle();
    return hadHeld;
  }

  /**
   * The pane closed. `stopFollowing` closes its
   * output stream, which sends what the bound input queued, and the bound input closes after it and
   * is waited on until it is told `closed`. What still waits goes then, on a stream the binding
   * opens for it.
   */
  public close(stopFollowing: () => void): void {
    this.#isFollowed = false;
    this.#onRefusal = undefined;
    this.#onBlocked = undefined;
    const bound = this.#bound;
    this.#bound = undefined;
    stopFollowing();
    if (bound !== undefined) {
      this.#closeInput(bound);
    }
    this.#settle();
  }

  #send(typed: Exclude<UnsentShellInput, { kind: "queued" }>): void {
    if (this.#isGone || this.#blocked) return;
    const text = typed.kind === "keys" ? typed.data : typed.text;
    if (!text) return;
    if (
      this.#bound !== undefined &&
      this.#closing.size === 0 &&
      this.#held.length === 0 &&
      this.#returned.length === 0
    ) {
      sendHeld(this.#bound.input, typed);
      return;
    }
    // A paste is one gesture. Never queue a prefix or let a later Enter overtake it.
    if (!this.#reserve(text)) {
      this.#blocked = true;
      this.#onBlocked?.(true);
      return;
    }
    this.#held.push(typed);
  }

  #reserve(text: string): boolean {
    if (text.length > this.#remaining) return false;
    const bytes = measureUtf8ByteLength(text);
    if (bytes > this.#remaining) return false;
    this.#remaining -= bytes;
    return true;
  }

  #resumeInput(): void {
    this.#remaining = TERMINAL_WRITE_MAX_BYTES;
    if (this.#blocked) {
      this.#blocked = false;
      this.#onBlocked?.(false);
    }
  }

  /** Closes an input the binding opened, waiting on it until it is told `closed`. */
  #closeInput(opened: OpenedInput): void {
    this.#closing.add(opened.token);
    opened.input.close();
  }

  /** A write refused or taken: told to the pane that follows, else a refusal kept for the next. */
  #hearRefusal(refusal: Refusal | undefined): void {
    if (this.#isGone) return;
    if (this.#onRefusal !== undefined) {
      this.#onRefusal(refusal);
    } else if (refusal !== undefined) {
      this.#keptRefusal = refusal;
    }
  }

  /**
   * Holds what one of this binding's inputs handed back, after what came back before it and ahead
   * of what was typed; it waits for the next flush, since the input that handed it back takes
   * nothing more.
   */
  #takeBack(token: OpenedInput["token"], unsent: UnsentShellInput): void {
    if (this.#isGone || (token !== this.#bound?.token && !this.#closing.has(token))) {
      return;
    }
    this.#returned.push(unsent);
    // These bytes were accepted before the gap. Keep all of them even if they
    // exceed the offline allowance, and stop accepting more until they drain.
    if (unsent.kind === "queued") {
      for (const write of unsent.writes) {
        if (!this.#reserve(write.data)) {
          this.#remaining = 0;
          break;
        }
      }
    } else if (!this.#reserve(unsent.kind === "keys" ? unsent.data : unsent.text)) {
      this.#remaining = 0;
    }
  }

  /** Sends what is held, in order, once a subscription is bound and no closed input is pending. */
  #flushHeld(): void {
    const bound = this.#bound;
    if (bound !== undefined && this.#closing.size === 0) {
      const returned = this.#returned.splice(0);
      const typed = this.#held.splice(0);
      this.#resumeInput();
      for (const held of returned) sendHeld(bound.input, held);
      for (const held of typed) {
        sendHeld(bound.input, held);
      }
    }
    this.#settle();
  }

  /**
   * With no pane following: once no closed input is pending, opens the shell's stream to send what
   * waits, closes it and its input once nothing does, then, once that input is told `closed`,
   * tells the app the binding is idle.
   */
  #settle(): void {
    if (this.#isFollowed || this.#closing.size > 0) {
      return;
    }
    if (this.#held.length + this.#returned.length > 0) {
      if (this.#stopSending === undefined) {
        // An immediate open can drain the queue before followOutput returns its disposer.
        let endedOnOpen = false;
        this.#stopSending = () => {
          endedOnOpen = true;
        };
        const stop = this.#followOutput((delivery) => this.#takeSendingDelivery(delivery));
        if (endedOnOpen) stop();
        else this.#stopSending = stop;
      }
      return;
    }
    const stopSending = this.#stopSending;
    if (stopSending !== undefined) {
      this.#stopSending = undefined;
      const bound = this.#bound;
      this.#bound = undefined;
      stopSending();
      if (bound !== undefined) {
        this.#closeInput(bound);
        return;
      }
    }
    this.#onIdle();
  }

  /** What the stream opened for a closed pane's input says; it draws nothing. */
  #takeSendingDelivery(delivery: ShellOutputDelivery): void {
    switch (delivery.kind) {
      case "opened":
        this.bind(delivery.subscriptionId);
        return;
      case "ended":
        this.bind(undefined);
        return;
      case "frame":
        return;
      case "reopenRefusal":
        if (isShellGone(delivery.refusal)) {
          this.dropHeld();
        }
        return;
    }
  }
}

/** Whether a re-open's refusal says the shell is gone, with its session or alone. */
export function isShellGone(refusal: Refusal | undefined): boolean {
  return refusal !== undefined && SHELL_GONE_CODES.has(refusal.code);
}

/** One input the binding opened, and the token its answers are known by. */
interface OpenedInput {
  readonly token: object;
  readonly input: ShellInput;
}

/** The refusals of a re-open that say the shell is gone, with its session or alone. */
const SHELL_GONE_CODES: ReadonlySet<string> = new Set<RefusalCode>([
  "terminal.notFound",
  "session.notFound",
]);

function sendHeld(input: ShellInput, held: UnsentShellInput): void {
  switch (held.kind) {
    case "keys":
      input.typeKeys(held.data);
      return;
    case "paste":
      input.pasteText(held.text);
      return;
    case "queued":
      input.resubmit(held.writes);
      return;
  }
}
