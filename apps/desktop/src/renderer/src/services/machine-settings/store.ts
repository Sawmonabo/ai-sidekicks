// The store that folds the service's answers about the machine's settings file into a
// snapshot; `holder.ts` owns its lifetime.

import { deepEqual } from "@ai-sidekicks/contracts/schema-check";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import {
  MACHINE_ACCOUNT_SWITCHING_CHANGED_CODE,
  MACHINE_WAKE_HELPER_CLEANUP_FAILED_CODE,
  type MachineSettings,
  type MachineSettingsChange,
  type MachineSettingsReading,
} from "@ai-sidekicks/contracts/machine/settings";
import { NOT_ANSWERING_MESSAGE } from "#shared/daemon/status-topic.js";
import { MACHINE_SETTINGS_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import { RealClock, type Clock } from "#renderer/lib/clock.js";
import { Emitter } from "#renderer/lib/emitter.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { RefreshScheduler, type RefreshReason } from "#renderer/lib/reads/refresh/scheduler.js";
import {
  NO_TRIGGERING_EVENT_KINDS,
  type ReadTriggerTarget,
} from "#renderer/store/reads/triggers.js";
import { normalizeWireRejection, type RejectionFallback } from "#renderer/lib/wire/rejection.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import type { TransportReconnectSignal } from "#renderer/services/transport/reconnect.js";
import { GenerationLatch } from "#renderer/lib/reads/generation-latch.js";
import {
  NOTHING_CHOSEN,
  accountSwitchingKey,
  isPolicyKey,
  savedSetting,
  type MachineSettingKey,
  type MachineSettingsChanges,
  type MachineSettingsMember,
  type MachineSettingsWriteRefusal,
  type MachineSettingsSnapshot,
} from "./snapshot.js";

/**
 * The latch key a write's answer is installed under.
 *
 * One key for every member: every answer is the whole file, so an older answer landing after
 * a newer write's answer or a feed delivery is stale whichever member it was about.
 */
const ANSWER_KEY = "answer";

/** These edits need a current reading because they replace a complete value. */
const REPLACEMENT_SETTINGS: readonly MachineSettingKey[] = [
  "environmentRows",
  "branchNamePattern",
  "cloneFolder",
];

/** The subsystem a refused settings write names as its author. */
const MACHINE_SETTINGS_WRITE_ORIGIN = "machine-settings-write";

/**
 * What a rejected write that carried no code of its own reads as. Never the rejection's own
 * message, which crosses IPC with the channel's name in it.
 */
const MACHINE_SETTINGS_WRITE_FAILED: RejectionFallback = {
  code: "machine-settings-write-failed",
  detail: NOT_ANSWERING_MESSAGE,
};

/** The live file, updates and one read after a partial success. */
export type MachineSettingsService = Pick<
  PlatformBridge["machineSettings"],
  "read" | "write" | "subscribe"
>;

/**
 * The machine settings for one window.
 *
 * The bridge's subscription delivers the file as it stands and then each written change.
 * Only a committed wake opt-out with failed cleanup needs a separate read. A feed that
 * could not open, or ended before delivering, publishes why and is retried by itself on the
 * retry waits until its retries are spent, and again whenever the transport comes back or the
 * window regains focus; the store publishes which of the two it is in. One that ended after
 * delivering opens again at once, and its first delivery is the file as it stands, so nothing
 * written meanwhile is missed.
 */
export class MachineSettingsStore implements ReadTriggerTarget {
  /** Empty: no session event bears on the machine's settings file. */
  public readonly triggeringEventKinds: ReadonlySet<string> = NO_TRIGGERING_EVENT_KINDS;
  readonly #machineSettings: MachineSettingsService;
  readonly #transportReconnect: TransportReconnectSignal;
  readonly #changes = new Emitter<void>("machine settings change");
  /** The clock the feed's waits and the triggered reads run on. */
  readonly #clock: Clock = new RealClock();
  /**
   * The feed's timed retries after a refusal, kept across a `Try again`'s re-open so a press reads
   * again without starting the retries over; only a delivery does.
   */
  readonly #feedRetries = new ReadRetries(this.#clock);
  /** Coalesces the triggers' reads, which several pages may each report, into one re-open. */
  readonly #triggeredReads = new RefreshScheduler({
    clock: this.#clock,
    perform: () => {
      this.#reopenWhileRefused();
      return Promise.resolve();
    },
  });
  #snapshot: MachineSettingsSnapshot = NOTHING_CHOSEN;
  #unsubscribe: Unsubscribe | undefined;
  #disposed = false;
  #readingCurrent: (() => boolean) | undefined;
  /**
   * Whether a write's answer may still install; a later write or a feed delivery supersedes
   * it. Separate from the terminal disposed flag.
   */
  readonly #answers = new GenerationLatch();
  /** Writes in flight per member; a count, so one of two settling does not clear the row. */
  readonly #writesInFlight = new Map<MachineSettingKey, number>();
  /** The change each refused member asked for, so a retry sends exactly what was refused. */
  readonly #refusedChanges = new Map<MachineSettingKey, MachineSettingsChange>();

  public constructor(
    machineSettings: MachineSettingsService,
    transportReconnect: TransportReconnectSignal,
  ) {
    this.#machineSettings = machineSettings;
    this.#transportReconnect = transportReconnect;
  }

  public snapshot(): MachineSettingsSnapshot {
    return this.#snapshot;
  }

  public subscribe(sink: () => void): Unsubscribe {
    return this.#changes.subscribe(sink);
  }

  /** Subscribe to the service's feed. Idempotent, because strict mode mounts an effect twice. */
  public start(): void {
    if (this.#unsubscribe !== undefined || this.#disposed) {
      return;
    }
    // The feed's first delivery is the file as it stands, so a re-open needs no read of its own.
    this.#unsubscribe = openReopeningSubscription({
      signal: this.#transportReconnect,
      subject: MACHINE_SETTINGS_STREAM,
      open: (deliver, onEnded, isCurrent) => {
        return this.#machineSettings.subscribe((reading) => {
          if (!isCurrent()) return;
          const connection = this.#transportReconnect.connection;
          this.#readingCurrent = () =>
            isCurrent() &&
            connection === this.#transportReconnect.connection &&
            this.#transportReconnect.reachability !== "unreachable";
          deliver(reading);
        }, onEnded);
      },
      onFrame: (reading: MachineSettingsReading) => {
        this.#install(reading);
      },
      onReopenRefusal: (refusal) => {
        if (!this.#disposed) {
          this.#publish({
            ...this.#snapshot,
            readRefusal: refusal,
            readRetryStanding: this.#feedRetries.standing,
          });
        }
      },
      firstOpenFailure: "refuseAndRetry",
      clock: this.#clock,
      retries: this.#feedRetries,
    });
  }

  /** Open the feed again at once, as a failed read's `Try again` asks, dropping its refusal. */
  public readAgain(): void {
    if (this.#disposed) {
      return;
    }
    this.#unsubscribe?.();
    this.#unsubscribe = undefined;
    this.#publish({ ...this.#snapshot, readRefusal: undefined });
    this.start();
  }

  /**
   * Ask for a read, as the window's return does: coalesced, it opens the feed again only if its
   * last open was refused, since a held feed is already live.
   */
  public requestRead(reason: RefreshReason): void {
    this.#triggeredReads.request(reason);
  }

  /** Terminal. A reply landing after this writes nothing. */
  public dispose(): void {
    this.#disposed = true;
    this.#triggeredReads.dispose();
    this.#unsubscribe?.();
    this.#unsubscribe = undefined;
  }

  /**
   * Choose one member's value.
   *
   * The service's answer (the file as written) is installed unless newer news arrived first.
   * A rejected write records the service's refusal against the member, which stops pending
   * and keeps the stored value, so the control reads the value it had.
   */
  public async choose<Member extends MachineSettingsMember>(
    member: Member,
    value: MachineSettingsChanges[Member],
    owner?: Window,
  ): Promise<void> {
    // A key known only as a type parameter widens the literal to an index signature, so the one
    // change arm `member` keys is named here.
    const change: MachineSettingsChange = { [member]: value } as Extract<
      MachineSettingsChange,
      Record<Member, unknown>
    >;
    if (member !== "accountSwitching") {
      await this.#write(member, change, owner);
    } else if ("accountSwitching" in change) {
      await this.#write(
        accountSwitchingKey(change.accountSwitching.policy.provider),
        change,
        owner,
      );
    }
  }

  /** Send a refused member's change again; a member with no refusal standing sends nothing. */
  public async retry(member: MachineSettingKey, owner?: Window): Promise<void> {
    const change = this.#refusedChanges.get(member);
    if (
      member === "wakeForWindowStart" &&
      this.#snapshot.refusalByMember.get(member)?.code ===
        MACHINE_WAKE_HELPER_CLEANUP_FAILED_CODE &&
      this.#snapshot.reading?.settings.wakeForWindowStart
    ) {
      // The verification read failed. Never send an old off while the switch still reads on.
      this.readAgain();
      return;
    }
    if (change === undefined) return;
    if (requiresCurrentReading(member) && !this.#readingCurrent?.()) {
      // Keep the refusal until the new stream confirms the value. A read
      // never replays a write by itself.
      this.readAgain();
      return;
    }
    await this.#write(member, change, owner);
  }

  async #write(
    member: MachineSettingKey,
    change: MachineSettingsChange,
    owner?: Window,
  ): Promise<void> {
    if (
      this.#disposed ||
      ((member === "backup" ||
        member === "voice" ||
        member === "notifications" ||
        isPolicyKey(member)) &&
        this.#writesInFlight.has(member))
    )
      return;
    const answer = this.#answers.supersedeAndClaim(this, ANSWER_KEY);
    const replacesValue = requiresCurrentReading(member);
    // A later edit or a newer saved value supersedes a delayed refusal.
    const attempt =
      member === "wakeForWindowStart" || replacesValue
        ? this.#answers.supersedeAndClaim(this, member)
        : undefined;
    this.#writesInFlight.set(member, (this.#writesInFlight.get(member) ?? 0) + 1);
    this.#refusedChanges.delete(member);
    this.#publish({
      ...this.#snapshot,
      pendingMembers: this.#pendingMembers(),
      refusalByMember: this.#refusalsWith(member, undefined),
    });
    let written: MachineSettings | undefined;
    let refusal: MachineSettingsWriteRefusal | undefined;
    try {
      const write =
        replacesValue && !this.#readingCurrent?.()
          ? Promise.reject(new Error(NOT_ANSWERING_MESSAGE))
          : this.#machineSettings.write(change);
      written = await pendingSaves.writing(write, undefined, owner);
    } catch (error) {
      const failure = normalizeWireRejection(
        MACHINE_SETTINGS_WRITE_ORIGIN,
        error,
        MACHINE_SETTINGS_WRITE_FAILED,
      );
      if ("accountSwitching" in change) {
        refusal = { ...failure, accountSwitching: change.accountSwitching };
      } else if ("notifications" in change) {
        const edit = change.notifications;
        refusal = {
          ...failure,
          notificationField: edit.field === "mailbox" ? edit.change.field : edit.field,
          ...("kind" in edit ? { notificationKind: edit.kind } : {}),
        };
      } else {
        refusal =
          "backup" in change
            ? { ...failure, backupField: "folder" in change.backup ? "folder" : "automatic" }
            : "voice" in change
              ? { ...failure, voiceField: "mode" in change.voice ? "mode" : "dictationLanguage" }
              : failure;
      }
    }
    if (
      !this.#disposed &&
      refusal?.code === MACHINE_WAKE_HELPER_CLEANUP_FAILED_CODE &&
      member === "wakeForWindowStart" &&
      attempt?.isCurrent &&
      (await this.#wakeEnabledAfterCleanup())
    ) {
      refusal = undefined;
    }
    this.#settleWrite(member);
    if (this.#disposed) {
      return;
    }
    const reading =
      written !== undefined && answer.isCurrent ? { settings: written } : this.#snapshot.reading;
    answer.release();
    // A newer policy can arrive before the refusal. Report the conflict either way, but
    // never offer to replay the policy that would overwrite the other window's choices.
    const policyConflict =
      isPolicyKey(member) && refusal?.code === MACHINE_ACCOUNT_SWITCHING_CHANGED_CODE;
    if (!policyConflict && attempt !== undefined && !attempt.isCurrent) {
      this.#publish({ ...this.#snapshot, pendingMembers: this.#pendingMembers() });
      return;
    }
    attempt?.release();
    if (refusal !== undefined && !policyConflict) {
      this.#refusedChanges.set(member, change);
    }
    this.#publish({
      ...this.#snapshot,
      reading,
      pendingMembers: this.#pendingMembers(),
      refusalByMember: this.#refusalsWith(member, refusal),
    });
    if (policyConflict) this.readAgain();
  }

  // The service committed off but a later enable can replace it before the feed arrives.
  // A delivery during this read remains authoritative, including a coalesced on → on.
  async #wakeEnabledAfterCleanup(): Promise<boolean> {
    const before = this.#snapshot.reading;
    try {
      const reading = await this.#machineSettings.read();
      if (this.#snapshot.reading === before) {
        this.#install(reading);
        return reading.settings.wakeForWindowStart;
      }
    } catch {
      if (this.#snapshot.reading === before) {
        this.readAgain();
        return false;
      }
    }
    return this.#snapshot.reading?.settings.wakeForWindowStart === true;
  }

  #install(reading: MachineSettingsReading): void {
    if (this.#disposed) {
      return;
    }
    this.#answers.supersede(this, ANSWER_KEY);
    this.#publish({
      ...this.#snapshot,
      reading,
      readRefusal: undefined,
      readRetryStanding: this.#feedRetries.standing,
    });
  }

  /** A window return re-opens only a refused feed; a held one is already live. */
  #reopenWhileRefused(): void {
    if (this.#snapshot.readRefusal !== undefined) {
      this.readAgain();
    }
  }

  #settleWrite(member: MachineSettingKey): void {
    const remaining = (this.#writesInFlight.get(member) ?? 1) - 1;
    if (remaining === 0) {
      this.#writesInFlight.delete(member);
    } else {
      this.#writesInFlight.set(member, remaining);
    }
  }

  /** The refusals with `member`'s replaced, or dropped where `refusal` is `undefined`. */
  #refusalsWith(
    member: MachineSettingKey,
    refusal: MachineSettingsWriteRefusal | undefined,
  ): ReadonlyMap<MachineSettingKey, MachineSettingsWriteRefusal> {
    const refusals = new Map(this.#snapshot.refusalByMember);
    if (refusal === undefined) {
      refusals.delete(member);
    } else {
      refusals.set(member, refusal);
    }
    return refusals;
  }

  /** The members still in flight, copied so a published snapshot never changes under a reader. */
  #pendingMembers(): ReadonlySet<MachineSettingKey> {
    return new Set(this.#writesInFlight.keys());
  }

  #publish(next: MachineSettingsSnapshot): void {
    let refusals: Map<MachineSettingKey, MachineSettingsWriteRefusal> | undefined;
    const retire = (member: MachineSettingKey): void => {
      this.#answers.supersede(this, member);
      if (this.#refusedChanges.delete(member)) {
        refusals ??= new Map(next.refusalByMember);
        refusals.delete(member);
      }
    };
    // Both a feed delivery and another write's answer replace the entire file.
    if (next.reading !== this.#snapshot.reading) {
      for (const member of [...this.#writesInFlight.keys(), ...this.#refusedChanges.keys()]) {
        if (
          requiresCurrentReading(member) &&
          !deepEqual(
            savedSetting(next.reading, member),
            savedSetting(this.#snapshot.reading, member),
          )
        )
          retire(member);
      }
    }
    if (
      next.reading?.settings.wakeForWindowStart &&
      (!this.#snapshot.reading?.settings.wakeForWindowStart ||
        (next.reading !== this.#snapshot.reading &&
          next.refusalByMember.get("wakeForWindowStart")?.code ===
            MACHINE_WAKE_HELPER_CLEANUP_FAILED_CODE))
    ) {
      retire("wakeForWindowStart");
    }
    this.#snapshot = refusals ? { ...next, refusalByMember: refusals } : next;
    this.#changes.emit();
  }
}

function requiresCurrentReading(member: MachineSettingKey): boolean {
  return isPolicyKey(member) || REPLACEMENT_SETTINGS.includes(member);
}
