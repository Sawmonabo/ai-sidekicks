// The messages a window and main exchange with the client helper: the requests each makes and the
// answers it gets, on the window's port or main's parentPort, and a window's typing into a shell
// with what it is told of the writes. Everything crosses by structured clone: a reply's JSON stays
// the text the daemon sent, parsed once by whoever reads it, and bytes cross as `Uint8Array`
// straight to the window that asked, never through main.

import type { MainProcessState } from "./status-topic.js";
import type { JsonRpcError } from "@ai-sidekicks/contracts/jsonrpc/message";
import type { SubscriptionId } from "@ai-sidekicks/contracts/jsonrpc/streaming";

import type { FilePathRef, ShellWriteAnswer, UnsentShellWrite } from "../preload-api.js";
import type { DaemonSubscriptionEnd } from "./forwarding.js";

/**
 * What main or a window asks the helper: a call, a stream opened, or the cancel of either. Each id
 * is the asker's own, unique among its open calls or streams.
 */
export type ClientHelperRequest =
  | {
      readonly kind: "call";
      readonly callId: number;
      readonly method: string;
      readonly params: unknown;
      /** The bytes each `{"$bytes": n}` placeholder in `params` names, in placeholder order. */
      readonly attachments: readonly Uint8Array[];
    }
  | { readonly kind: "call.cancel"; readonly callId: number }
  | {
      readonly kind: "stream.open";
      readonly streamId: number;
      readonly method: string;
      readonly params: unknown;
      readonly attachments: readonly Uint8Array[];
    }
  | { readonly kind: "stream.close"; readonly streamId: number };

/**
 * What the helper answers on the channel a request came from. A call ends once, served, refused in
 * the wire's error shape, unsendable when the helper never sent it, or failed on the helper's side
 * by its message. A stream that opened sends the daemon's acknowledgment first, then each value,
 * and its end once, unless the asker closed it.
 */
export type ClientHelperAnswer =
  | {
      readonly kind: "call.served";
      readonly callId: number;
      /** The reply's JSON text as the daemon sent it. */
      readonly json: string;
      readonly attachments: readonly Uint8Array[];
      /** Each path the reply offers to open, and the token main minted for it. */
      readonly fileRefs?: Readonly<Record<string, FilePathRef>>;
    }
  | { readonly kind: "call.refused"; readonly callId: number; readonly refusal: JsonRpcError }
  /**
   * The request was not sent: it broke its method's contract or carried a file token main would not
   * swap. Why goes to main's log alone.
   */
  | { readonly kind: "call.unsendable"; readonly callId: number }
  | { readonly kind: "call.failed"; readonly callId: number; readonly message: string }
  | {
      readonly kind: "stream.opened";
      readonly streamId: number;
      /** The daemon's acknowledgment of the subscribe, as JSON text. */
      readonly json: string;
      readonly attachments: readonly Uint8Array[];
    }
  | {
      readonly kind: "stream.value";
      readonly streamId: number;
      readonly json: string;
      readonly attachments: readonly Uint8Array[];
      /** Each path the value offers to open, and the token main minted for it. */
      readonly fileRefs?: Readonly<Record<string, FilePathRef>>;
    }
  | {
      readonly kind: "stream.ended";
      readonly streamId: number;
      readonly end: DaemonSubscriptionEnd;
    };

/**
 * What a window types or pastes into a shell, or sends again of what an earlier input of the pane
 * handed back, bound to the typing pane's open output subscription, which the helper sends through
 * the client's one queue for that shell.
 */
export type ClientHelperShellInput =
  | {
      readonly kind: "shell.keys";
      readonly outputSubscriptionId: SubscriptionId;
      readonly data: string;
    }
  | {
      readonly kind: "shell.paste";
      readonly outputSubscriptionId: SubscriptionId;
      readonly text: string;
    }
  | {
      readonly kind: "shell.resubmit";
      readonly outputSubscriptionId: SubscriptionId;
      readonly writes: readonly UnsentShellWrite[];
    };

/**
 * What a window sends the helper: a request main makes too, a pane's input to a shell, or the close
 * of a pane's input, after which the window sends it nothing more: what the helper holds of it is
 * handed back, and then the window is told the input is closed.
 */
export type ClientHelperWindowRequest =
  | ClientHelperRequest
  | ClientHelperShellInput
  | { readonly kind: "machine.reconnect" }
  | { readonly kind: "shell.close"; readonly outputSubscriptionId: SubscriptionId };

/**
 * What the helper sends a window: an answer main gets too, or what a pane is told of its writes,
 * the input handed back unsent among them.
 */
export type ClientHelperWindowAnswer =
  | ClientHelperAnswer
  | { readonly kind: "machine.status"; readonly status: MainProcessState }
  | {
      readonly kind: "shell.writeAnswered";
      /** The output subscription of the pane whose write it answers. */
      readonly outputSubscriptionId: SubscriptionId;
      readonly answer: ShellWriteAnswer;
    };
