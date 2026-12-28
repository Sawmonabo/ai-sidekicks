# Voice Payload Contracts

Part of [API Payload Contracts](./api-payload-contracts.md), which holds the shared types, the error envelope and the conventions every shape here uses.

## Voice Method Registry (Plan-003)

`/voice` opens a list of the actions declared by the session’s provider. `/voice dictate` prepares Dictate and `/voice call` prepares Live call. Each action starts with the microphone off. The daemon keeps one selection for this machine, shared by its windows and devices and cleared on restart. `/voice off` clears the matching selection in the addressed session. `/voice hold` and `/voice tap` change only how speech starts.

- **Claude Code: dictation into the draft.** The window captures the microphone, cuts it to 16 kHz 16-bit mono and hands the frames to the daemon, which runs its own socket to Anthropic's speech service, one per recording, signed in with the session's account, and relays the words back. Dictation never passes through Claude Code, so no other Claude Code session hears it.
- **Codex: Codex's own spoken call.** The window is the call's WebRTC peer. The daemon passes the window's offer in `thread/realtime/start` on the service holding that session's live Codex conversation and returns Codex's answer from `thread/realtime/sdp`, routes Codex's `thread/realtime/*` notifications to the call by `threadId`, and, when a turn that answers a spoken message ends, sends its final answer to `thread/realtime/appendSpeech`, cut at 990 tokens, so the voice speaks it. A call belongs to the one conversation it is started on.

The mode, the call voice and the dictation language are keys in the machine's settings file, read and written through the preload bridge's `machineSettings.read()` / `machineSettings.write(change)` ([§Settings Surface Reads And Writes](./settings-payloads.md#settings-surface-reads-and-writes)):

- `voice.mode` is `hold` or `tap`, one for every provider, default `hold`. Saving a gesture or language updates only that field and preserves the other choices. Both gestures insert dictation into the draft for review. Only Send or Enter submits it.
- `voice.callVoice` holds the app-wide speaking voice preference across sign-ins. The optional `session.read` field `session.callVoice` is a separate override stored with the session’s console settings. Absence means “Use global”. Preserve both values across account and provider changes. While Codex lacks independent selection, neither value is editable. Never apply either by writing account settings or sending an unsupported field. Once independent selection works, resolve the session override or global choice at call start.
- `voice.dictationLanguage`: the language dictation sends, picked on the `Dictation language` row of Settings › Providers › Claude Code, under the line `Also the language Claude Code replies in. Applies to sessions started later.`. Missing, it follows Claude Code's own `language` as the person's Claude Code settings give it; a pick is passed to the app's Claude Code sessions as `language` in `--settings`, so it also sets the language Claude Code replies in there.

`/voice settings` in a session opens Settings › Providers at the selected action’s row, using the session’s sign-in. Before a session exists it opens the global row without creating a session. No method here carries the mode, and nothing is written into any provider's own configuration. From another device the device in hand is the microphone: dictation's frames reach the machine over the encrypted relay, and a call's offer and answer pass through the machine. The speech socket and `thread/realtime/appendSpeech` are the daemon's own, and no client calls them.

The window mints a private UUID for each start. Only the issuing connection and that operation id can write audio, subscribe or stop. A reconnecting recorder on the same device may resume with its id after its old connection closes. A disconnected call ends with its peer. Late writes and stops are harmless, and subscribing to an operation the caller no longer owns returns `voice.notOn`. The shared state and transcript never contain this id.

| Method | Procedure type | Request schema | Response schema |
| --- | --- | --- | --- |
| `voice.state.update` | `mutation` | `VoiceStateUpdateRequest` | `VoiceState` |
| `voice.state.subscribe` | `subscription` | `EmptyPayload` | `VoiceState` (stream) |
| `voice.dictation.start` | `mutation` | `VoiceDictationStartRequest` | `EmptyPayload` |
| `voice.dictation.write` | `mutation` | `VoiceDictationWriteRequest` | `EmptyPayload` |
| `voice.dictation.stop` | `mutation` | `VoiceDictationStopRequest` | `EmptyPayload` |
| `voice.dictation.subscribe` | `subscription` | `VoiceOperation` | `VoiceDictationFrame` (stream) |
| `voice.call.start` | `mutation` | `VoiceCallStartRequest` | `VoiceCallStartResponse` |
| `voice.call.stop` | `mutation` | `VoiceOperation` | `EmptyPayload` |
| `voice.call.subscribe` | `subscription` | `VoiceOperation` | `VoiceCallFrame` (stream) |
| `voice.list` | `query` | `VoiceListRequest` | `VoiceListResponse` |

Preparing or starting dictation on an ineligible account refuses `voice.accountNotEntitled` (403) with `{reason: signInKindNotEntitled, binding}`. Show the refused action only for that exact `VoiceBinding`, even when no action was prepared. Calls have independent checks. Preparing or starting either action can report a missing session, provider or current account (`session.notFound`, `provider.notFound`, `provider.account.notRegistered`). A missing action refuses `provider.capability.unsupported` with `{providerId, leg}`, where `leg` is `dictation` or `voiceCall`. A clear or start outside the prepared session and kind refuses `voice.notOn` (409). The original gesture and every retry carry the same `binding`. The daemon verifies the selection against the lead, registered account and current payer. A stale selection refuses `voice.notOn` before sending audio. A sign-in whose writer may still be active refuses both starts with `provider.account.signInInFlight`. A provider or account move ends the affected operation before transferring the conversation. Replacing a recording discards unfinished audio. Dictated words stay in the draft until Send or Enter.

A call requires the admitted account and a ready session. An unavailable service or connection refuses `provider.unavailable`. A signed-out account refuses `provider.account.notAuthenticated`. A confirmed spent allowance refuses `provider.account.allowanceExhausted` (429). An unanswered request can return `provider.timeout`. A failed start, including an unreadable sign-in, returns `voice.call.startFailed` (503). No voice display read is required.

`voice.list` reads the [speaking voice](../../reference/provider-wire/codex.md#threadrealtime--realtime-voice-gated) on an existing connection. An account target checks the current sign-in shown by global Settings. A session target requires the actual payer, live thread and connection of that session, including a pinned account or a WSL distribution. Never substitute another service or start one. Match the `selected` ID from `account/voiceSettings/read` to `voices[].voice` and show that entry’s `name`. An unknown provider refuses `provider.notFound`, and a provider without a call leg refuses `provider.capability.unsupported` with `leg` set to `voiceCall`. A failed lookup, stale target, missing connection or unmatched selection yields `selectedName: null`. On opening or changing sign-in, clear the old name and discard stale replies. A session row also refreshes on `agent.providerBinding.changed` and `agent.providerBinding.changeFailed`, since the session can finish switching after the default changes. Show the next-call name read-only with `Follows Codex` beneath it. When unknown, show just `Follows Codex`. Never infer the voice of an ongoing call.

```ts
type VoiceAction = "prepare" | "clear";
type VoiceKind = "dictation" | "call";

interface VoiceStateUpdateRequest {
  action: VoiceAction;
  sessionId: SessionId;
  kind: VoiceKind;
}

// A successful update returns the same shape as the first and subsequent subscription frames.
// Changing the selection records voiceEnded for its old session before recording voiceStarted
// with sessionId, voiceKind and mode for its new session. A refusal or repeat records nothing.
type VoiceState = { state: "off" } | { state: "prepared"; sessionId: SessionId; kind: VoiceKind };

interface VoiceOperation {
  operationId: string; // UUID
}

// A start carries the expected selection. An entitlement refusal carries the selection checked.
// The daemon selects the account. No credential travels with a start or refusal.
interface VoiceBinding {
  provider: ProviderId;
  accountId: ProviderAccountId;
  credentialGeneration: CredentialGeneration;
  pinned: boolean;
}

// Dictation, on a Claude Code session. The request carries no mode: hold or tap is the window's,
// read from the machine's settings file, and the socket runs the same in both.
interface VoiceDictationStartRequest extends VoiceOperation {
  binding: VoiceBinding;
  sessionId: SessionId;
}
// One frame of the recording's audio: 16 kHz 16-bit mono PCM, at most 100 ms (3,200 bytes) and whole
// 16-bit samples, sent as a `Bytes<2, 3200>` attachment beside the JSON. 600 frames a minute, about
// 32 KB a second. `sequenceNumber` counts the recording's frames from 0. After reconnecting, the
// window uses the same operation id and repeats any unacknowledged frame. The service drops a
// frame whose number it already holds.
interface VoiceDictationWriteRequest extends VoiceOperation {
  sequenceNumber: number;
  audio: Uint8Array;
}
// Ends the recording. `cancel: true` is Escape's: the recording is dropped and its words with it.
interface VoiceDictationStopRequest extends VoiceOperation {
  cancel: boolean;
}
// One push of the dictation stream. The speech service's in-progress words replace `inProgress`,
// and its settling of them moves them into `committed`; the draft shows the committed words, a
// space, then the words in progress, dimmed until they settle. `ended` closes the recording, with
// its failure or null.
type VoiceDictationFrame =
  | { kind: "words"; sessionId: SessionId; committed: string; inProgress: string }
  | { kind: "ended"; sessionId: SessionId; failure: VoiceDictationFailure | null };

// Why a recording ended without its words, each drawn as the strip's one-line refusal. Refusals
// about the microphone itself are the window's own.
type VoiceDictationFailure =
  // `No sound reached the microphone. Check the input device.`: only silent samples reached it.
  | { reason: "noSound" }
  // `No speech heard.`: the recording closed having heard sound but no words.
  | { reason: "noSpeech" }
  // `Couldn't send dictation.` with `Try again`: the connection failed after the one retry, or
  // the service refused with a 4xx other than 401 or 403.
  | { reason: "notSent" }
  // `Couldn’t sign in to <account>.` with `Sign in again`: the service refused the
  // account's sign-in (401 or 403).
  | { reason: "signInRefused" }
  // The speech service's own error, in its own words.
  | { reason: "serviceError"; message: string };

// A Codex call, started at the first hold or tap of Space once voice is on there. The daemon passes
// the offer in `thread/realtime/start` on that session's existing thread, includes the earlier
// spoken exchange and returns Codex's answer.
interface VoiceCallStartRequest extends VoiceOperation {
  binding: VoiceBinding;
  sessionId: SessionId;
  offerSdp: string; // non-empty
}
interface VoiceCallStartResponse {
  answerSdp: string; // non-empty
}
// `voice.call.stop` takes `VoiceOperation`, sent once the window has closed the call when voice
// is turned off or moves to another session.
// One push of the call stream: the call started; the words the call hears from the person as they
// arrive, then settled; the voice's reply, settled; the call ended, with its cause.
type VoiceCallFrame =
  | { kind: "started"; sessionId: SessionId }
  | { kind: "userTranscriptDelta"; sessionId: SessionId; delta: string }
  | { kind: "userTranscriptDone"; sessionId: SessionId; text: string }
  | { kind: "agentTranscriptDone"; sessionId: SessionId; text: string }
  | ({ kind: "ended"; sessionId: SessionId } & VoiceCallEndCause);
// Why a call ended: the daemon stopped it, Codex closed it with its own reason or none, or Codex
// reported an error in its own words.
type VoiceCallEndCause =
  | { cause: "stopped" }
  | { cause: "closed"; reason: string | null }
  | { cause: "error"; message: string }; // non-empty

type VoiceListTarget = { account: ProviderAccountId } | { session: SessionId };
interface VoiceListRequest {
  provider: ProviderId;
  target: VoiceListTarget;
}
// Read-only display for the next call. An unavailable selection yields null.
interface VoiceListResponse {
  selectedName: string | null; // non-empty when known
}
```
