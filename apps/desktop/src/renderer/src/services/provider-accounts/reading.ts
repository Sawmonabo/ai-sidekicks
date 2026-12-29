// One account registry per bridge. Opening the first reader starts both the notification
// stream and the list. Closing the last one abandons the list and all pending retries.

import type { ProviderAccountCurrentUpdateResponse } from "@ai-sidekicks/contracts/provider/account/methods";
import type {
  ProviderAccount,
  ProviderAccountId,
  ProviderAccountListResponse,
  ProviderAccountNotification,
} from "@ai-sidekicks/contracts/provider/account/record";

import type { Clock } from "#renderer/lib/clock.js";
import { coerceToRefusal } from "#renderer/lib/coerce-to-refusal.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { ReadRetries, type RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import { RefreshScheduler, type RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import { keepStandingRefusal } from "#renderer/lib/reads/refresh/standing-refusal.js";
import { isReadAbandoned, settleUnlessAbandoned } from "#renderer/lib/reads/scope.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";
import { PROVIDER_ACCOUNT_NOTICE_STREAM } from "#shared/daemon/streams.js";
import { BridgeFeeds } from "../daemon/bridge-feeds.js";
import { callDaemon, type DaemonReply } from "../daemon/reply.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";
import {
  ProviderAccountDeliveries,
  type AccountChange,
  type ContinuingAccounts,
  type ProviderSignInEvents,
} from "./deliveries.js";

/** The last registry keeps a sign-in mounted during a failed background refresh. */
export type ProviderAccountState = PushDrivenReadState<Registry> & {
  readonly lastRegistry?: Registry;
  readonly continuingAccounts?: ContinuingAccounts;
};

/** All readers and default moves on this bridge follow the same registry. */
export class ProviderAccountRead {
  readonly #bridge: PlatformBridge;
  readonly #clock: Clock;
  readonly #answers = new Emitter<DaemonReply<Registry>>("account list answer");
  #active: ActiveRead | undefined;
  #moving: Promise<void> | undefined;
  public readonly signIns: ProviderSignInEvents = new Emitter("provider sign-in");
  public readonly feed: SharedFeed<ProviderAccountState, ProviderAccountState> = new SharedFeed<
    ProviderAccountState,
    ProviderAccountState
  >(
    (publish) => {
      const active = this.#open(publish);
      this.#active = active;
      return () => {
        this.#active = undefined;
        active.close();
      };
    },
    { initial: { kind: "not-loaded" }, open: () => (_previous, next) => next },
  );

  /** A focus or a press refreshes every visible view without replacing the sign-in stream. */
  public readonly refresh = (reason: RefreshReason): void => {
    this.#active?.refresh(reason);
  };

  public constructor(bridge: PlatformBridge, clock: Clock) {
    this.#bridge = bridge;
    // The bridge may outlive the first window. Its read has timers but never paints a frame.
    this.#clock = clock.withFrames({});
  }

  /** A row or command already names the chosen account. */
  public setCurrent(accountId: ProviderAccountId): Promise<MoveReply> {
    return this.#serialize(() => this.#move(accountId));
  }

  /** A shortcut starts from the default committed by the preceding move and waits for release. */
  public chooseCurrent(signal: AbortSignal, choose: ChooseAccount): Promise<MoveReply | undefined> {
    return this.#serialize(async () => {
      if (signal.aborted) return;
      const next = Promise.withResolvers<DaemonReply<Registry>>();
      const stopWaiting = this.#answers.subscribe(next.resolve);
      const active = this.#active;
      const release = this.feed.watch(() => undefined);
      try {
        // The first watcher already opened the stream and requested its list.
        active?.requestFresh();
        const answer = await settleUnlessAbandoned(next.promise, signal);
        if (answer.status === "abandoned" || isReadAbandoned(signal)) return;
        const accountId = await choose(answer.value);
        if (isReadAbandoned(signal) || accountId === undefined) return;
        return await this.#move(accountId);
      } finally {
        stopWaiting();
        release();
      }
    });
  }

  #serialize<T>(move: () => Promise<T>): Promise<T> {
    const result = this.#moving ? this.#moving.then(move) : move();
    const settled = (): void => {
      if (this.#moving === queued) this.#moving = undefined;
    };
    const queued = result.then(settled, settled);
    this.#moving = queued;
    return result;
  }

  async #move(accountId: ProviderAccountId): Promise<MoveReply> {
    const reply = await callDaemon(this.#bridge, "provider.account.current.update", { accountId });
    if (reply.status === "served") this.#active?.requestFresh(reply.value.account);
    return reply;
  }

  #open(publish: (state: ProviderAccountState) => void): ActiveRead {
    const bridge = this.#bridge;
    const clock = this.#clock;
    const signIns = this.signIns;
    const listRetries = new ReadRetries(clock);
    const streamRetries = new ReadRetries(clock);
    let streamRefused = false;
    let opening: PromiseWithResolvers<void> | undefined;
    let hasOpened = false;
    let closed = false;
    let pending: AbortController | undefined;
    const deliveries = new ProviderAccountDeliveries({
      clock,
      signIns,
      onChanged: (change) => {
        publishChanges(change);
        scheduler.request("terminal-event");
      },
      onSupersededRead: () => {
        publishChanges("gap");
        supersede("gap-repull");
      },
    });
    const publishChanges = (change: AccountChange | "gap", moved?: ProviderAccount): void => {
      const state = this.feed.state;
      const previous = state.kind === "loaded" ? state.value : state.lastRegistry;
      if (!previous || (state.kind !== "loaded" && !state.continuingAccounts)) return;
      // A switch can arrive as two changes, first clearing the old default. Never pair
      // intermediate account rows with the preceding readiness or give them to a shortcut.
      if (change === "usage") {
        if (state.kind === "loaded") publish({ ...state, value: deliveries.withUsage(previous) });
      } else if (change === "gap") {
        publish({ kind: "not-loaded", lastRegistry: previous });
      } else if (moved || state.continuingAccounts || !deliveries.identitiesMatch(previous)) {
        publish({
          kind: "not-loaded",
          lastRegistry: previous,
          continuingAccounts: deliveries.continuingAccounts(
            previous,
            state.continuingAccounts,
            moved,
          ),
        });
      }
    };
    const fail = (
      refusal: ExtendedRefusal,
      retryStanding: RetryStanding,
      reasons: readonly RefreshReason[],
    ): void => {
      const previous = this.feed.state;
      const held = previous.kind === "failed" ? previous.refusal : undefined;
      const lastRegistry = previous.kind === "loaded" ? previous.value : previous.lastRegistry;
      const failure = keepStandingRefusal(held, refusal, reasons);
      publish({
        kind: "failed",
        refusal: failure,
        retryStanding,
        ...(lastRegistry && { lastRegistry }),
      });
      this.#answers.emit({ status: "refused", refusal: failure });
    };
    const failList = (failure: unknown, reasons: readonly RefreshReason[]): void => {
      deliveries.releaseHold();
      const standing = listRetries.noteFailed(() => scheduler.request("timed-retry"));
      fail(coerceToRefusal(failure, "provider-accounts"), standing, reasons);
    };
    const scheduler = new RefreshScheduler({
      clock,
      immediateInitialSubscribe: true,
      perform: async (reasons, round) => {
        if (closed) return;
        if (streamRefused) {
          if (reasons.includes("user-request") || reasons.includes("window-focus")) {
            closeStream();
            closeStream = openStream();
          }
          return;
        }
        if (!opening) return;
        const request = new AbortController();
        pending = request;
        const signal = AbortSignal.any([request.signal, round.signal]);
        try {
          // The subscription is installed by the service only when its id arrives.
          const opened = await settleUnlessAbandoned(opening.promise, signal);
          if (opened.status === "abandoned" || signal.aborted) return;
          deliveries.beginHold();
          const reply = await callDaemon(bridge, "provider.account.list", {}, { signal });
          if (isReadAbandoned(signal)) return;
          if (reply.status === "refused") {
            failList(reply.refusal, reasons);
            return;
          }
          deliveries.load(reply.value);
          const crossed = deliveries.releaseHold();
          listRetries.noteRead();
          if (crossed) scheduler.request("terminal-event");
          if (crossed === "accounts") {
            publishChanges(crossed);
            return;
          }
          const value = deliveries.registry(reply.value.readiness);
          publish({ kind: "loaded", value });
          this.#answers.emit({ status: "served", value });
        } finally {
          pending = undefined;
        }
      },
      onError: (error) => {
        if (!closed && !streamRefused) failList(error, []);
      },
    });
    // A list started before a gap, overflow or committed move cannot settle a new selection.
    function abandon(): void {
      pending?.abort();
      const change = deliveries.releaseHold();
      if (change) publishChanges(change);
    }
    function supersede(reason: RefreshReason): void {
      abandon();
      scheduler.request(reason);
    }
    function openStream(): () => void {
      return openReopeningSubscription<ProviderAccountNotification | "opened">({
        signal: bridge.transportReconnect,
        subject: PROVIDER_ACCOUNT_NOTICE_STREAM,
        clock,
        retries: streamRetries,
        firstOpenFailure: "refuseAndRetry",
        open: (deliver, onEnded) => {
          streamRefused = false;
          opening = Promise.withResolvers<void>();
          supersede("subscribe");
          return bridge.daemon.subscribe(
            PROVIDER_ACCOUNT_NOTICE_STREAM,
            {},
            (frame) => deliver(frame as ProviderAccountNotification),
            (end) => {
              if (closed) return;
              opening = undefined;
              abandon();
              publishChanges("gap");
              onEnded(end);
            },
            () => deliver("opened"),
          );
        },
        onFrame: (frame) => {
          if (closed) return;
          if (frame === "opened") {
            opening?.resolve();
            if (hasOpened) signIns.emit({ kind: "reopened" });
            hasOpened = true;
            return;
          }
          deliveries.deliver(frame);
          if (frame.kind === "signInCompleted") scheduler.request("terminal-event");
        },
        onReopenRefusal: (refusal) => {
          if (refusal === undefined || closed) return;
          streamRefused = true;
          opening = undefined;
          pending?.abort();
          listRetries.cancel();
          deliveries.releaseHold();
          fail(refusal, streamRetries.standing!, []);
        },
      });
    }
    let closeStream = openStream();
    const stopReconnect = bridge.transportReconnect.subscribe(() => scheduler.request("reconnect"));
    return {
      refresh: (reason) => scheduler.request(reason),
      requestFresh: (moved) => {
        if (moved) publishChanges("accounts", moved);
        supersede("user-request");
      },
      close: () => {
        closed = true;
        stopReconnect();
        closeStream();
        scheduler.dispose();
        listRetries.cancel();
      },
    };
  }
}

/** A stable bridge identity across React mounts. A discarded render opens nothing. */
export function createProviderAccountRead(
  bridge: PlatformBridge,
  clock: Clock,
): ProviderAccountRead {
  return accounts.feedFor(bridge)(clock);
}

type Registry = ProviderAccountListResponse;
type MoveReply = DaemonReply<ProviderAccountCurrentUpdateResponse>;
type ChooseAccount = (reply: DaemonReply<Registry>) => Promise<ProviderAccountId | undefined>;

interface ActiveRead {
  readonly refresh: (reason: RefreshReason) => void;
  readonly requestFresh: (moved?: ProviderAccount) => void;
  readonly close: () => void;
}

const accounts = new BridgeFeeds((bridge) => {
  let reading: ProviderAccountRead | undefined;
  return (clock: Clock) => (reading ??= new ProviderAccountRead(bridge, clock));
});
