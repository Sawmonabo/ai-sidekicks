// A live link sends the current foreground fact immediately and repeats it while connected.
// The host owns the visibility test, the connection identity and how failures are reported.
import type { PresenceHeartbeatSendRequest } from "@ai-sidekicks/contracts/presence";

/** One heartbeat per connection, including replacement without an intervening disconnect. */
export class Presence<Link extends object> {
  readonly #visible: () => boolean;
  readonly #send: (link: Link, request: PresenceHeartbeatSendRequest) => void;
  readonly #deviceType: PresenceHeartbeatSendRequest["deviceType"];
  #last: boolean | undefined;
  #link: Link | undefined;
  #timer: ReturnType<typeof setTimeout> | undefined;

  constructor(
    deviceType: PresenceHeartbeatSendRequest["deviceType"],
    visible: () => boolean,
    send: (link: Link, request: PresenceHeartbeatSendRequest) => void,
  ) {
    this.#deviceType = deviceType;
    this.#visible = visible;
    this.#send = send;
  }

  /** Disarm before releasing a link. */
  follow(link: Link | undefined): void {
    if (link === this.#link) return;
    clearTimeout(this.#timer);
    this.#link = link;
    this.#last = undefined;
    this.changed();
  }

  /** Deliver a change immediately, including becoming hidden. */
  changed(): void {
    if (this.#link && this.#last !== this.#visible()) this.#beat();
  }

  #beat(): void {
    if (!this.#link) return;
    clearTimeout(this.#timer);
    this.#timer = setTimeout(() => this.#beat(), 15_000);
    this.#last = this.#visible();
    this.#send(this.#link, { deviceType: this.#deviceType, appVisible: this.#last });
  }
}
