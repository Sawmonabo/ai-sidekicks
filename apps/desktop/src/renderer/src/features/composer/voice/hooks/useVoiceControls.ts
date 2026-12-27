import { isElement } from "@floating-ui/utils/dom";
import { useEffect, useId } from "react";
import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { composerDraftKey } from "../../draft-line/draft-key.js";
import type { DraftLineCaret } from "../../draft-line/send/controller-contract.js";
import type { SpokenInsertion } from "#renderer/services/voice/controller.js";
import { hasThreeWords, insertSpeech } from "../words.js";
import { useVoice } from "./useVoice.js";

/** The active voice line, including a tentative overlay that never reaches the draft store. */
export interface SpeechLine {
  readonly placeholder: string;
  readonly locked: boolean;
  readonly heard: string;
  readonly preview?: ReturnType<typeof insertSpeech>;
}

/** Bind only the addressed line. All other sessions keep their ordinary Space and Escape. */
export function useVoiceControls(
  props: Pick<ComposerProps, "bridge" | "draftStore"> & {
    readonly sessionId: SessionId;
    readonly region: React.RefObject<HTMLElement | null>;
    readonly send: () => Promise<void>;
    readonly caret: DraftLineCaret;
  },
): SpeechLine | undefined {
  const { sessionId, bridge, region, draftStore, caret } = props;
  const { value, state, active, kind, mode, provider, accountId, ready } = useVoice(
    bridge,
    sessionId,
  );
  const providerName = provider?.provider;
  const binding = JSON.stringify([providerName, accountId, kind]);
  const composer = useId();
  const owner = useOwnerWindow();
  const clock = useClock();
  const destination = useLatestRef({ sessionId, draftStore, binding, send: props.send });
  const key = composerDraftKey(sessionId);

  useEffect(() => {
    const container = region.current;
    if (!container || !value) return;
    const line = draftLineIn(container);
    if (!line) return;
    if (active && providerName) value.checkBinding(sessionId, binding);
    if (!kind || !active || !ready) {
      const dismiss = (): void => value.dismiss(sessionId);
      line.addEventListener("input", dismiss);
      return () => line.removeEventListener("input", dismiss);
    }
    let first: SpokenInsertion | undefined;
    let touch: number | undefined;
    let held = false;
    let escaped = false;
    const current = (): SpokenInsertion => ({
      text: draftStore.read(key)?.text ?? "",
      start: line.selectionStart,
      end: line.selectionEnd,
    });
    const begin = (picked: VoiceMode, insert: SpokenInsertion): void => {
      if (value.snapshot().press || !line.isConnected || !owner.document.hasFocus()) return;
      value.silence(sessionId);
      draftStore.write(key, insert.text);
      value.begin({
        line,
        binding,
        composer,
        clock,
        kind,
        sessionId,
        mode: picked,
        insert,
        commit: (words, send) => {
          const here =
            line.isConnected &&
            destination.current.sessionId === sessionId &&
            destination.current.draftStore === draftStore &&
            destination.current.binding === binding;
          const now = draftStore.read(key)?.text ?? "";
          const changed = now !== insert.text;
          const insertion = changed ? { text: now, start: now.length, end: now.length } : insert;
          if (words === undefined) {
            if (!changed && here)
              caret.place({
                selectionStart: insert.start,
                selectionEnd: insert.end,
                textLength: insert.text.length,
              });
            return;
          }
          const { before, text } = insertSpeech(insertion, words, "");
          draftStore.write(key, text);
          if (!here) return;
          if (send && !changed && hasThreeWords(text)) void destination.current.send();
          else
            caret.place({
              selectionStart: before.length,
              selectionEnd: before.length,
              textLength: text.length,
            });
        },
      });
    };

    const consume = (event: Event): void => {
      event.preventDefault();
      event.stopImmediatePropagation();
    };
    const keyDown = (event: KeyboardEvent): void => {
      const reading = value.snapshot();
      if (value.kindFor(sessionId) !== kind || event.isComposing || !event.isTrusted) return;
      const press = reading.press;
      if (event.key === "Escape" && (press?.composer === composer || (escaped && event.repeat))) {
        consume(event);
        first = undefined;
        escaped = true;
        if (!event.repeat) value.cancel();
        return;
      }
      if (event.target !== line || (press && press.composer !== composer)) return;
      if (event.key === " " && event.repeat && held) {
        consume(event);
        return;
      }
      if (reading.notice) value.dismiss(sessionId);
      if (event.key !== " " || event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) {
        first = undefined;
        if (press?.kind === "dictation" && event.key === "Enter") consume(event);
        return;
      }
      if (press) {
        consume(event);
        if (press.mode === "tap" && !event.repeat) value.stop(true);
        return;
      }
      if (mode === "tap") {
        if (!line.value) {
          consume(event);
          if (!event.repeat) begin("tap", current());
        }
        return;
      }
      if (!event.repeat) {
        value.silence(sessionId);
        first = current();
        return;
      }
      if (!first) return;
      consume(event);
      held = true;
      const starting = first;
      first = undefined;
      const ordinary =
        starting.text.slice(0, starting.start) + " " + starting.text.slice(starting.end);
      if (line.value === ordinary || line.value === starting.text) begin("hold", starting);
    };
    const release = (send: boolean): void => {
      held = false;
      first = undefined;
      const press = value.snapshot().press;
      if (press?.composer === composer && press.mode === "hold") value.stop(send);
    };
    const blur = (): void => {
      escaped = false;
      held = false;
      first = undefined;
      touch = undefined;
      if (value.snapshot().press?.composer === composer) value.stop();
    };
    const keyUp = (event: KeyboardEvent): void => {
      if (!event.isTrusted) return;
      if (event.key === "Escape") escaped = false;
      if ((event.code === "Space" || event.key === " ") && touch === undefined) release(true);
    };
    const touchStart = (event: PointerEvent): void => {
      if (
        !event.isTrusted ||
        event.pointerType !== "touch" ||
        !event.isPrimary ||
        !isElement(event.target) ||
        value.snapshot().press
      )
        return;
      const button = event.target.closest(
        ".meridian-composer__send-icon--regular[data-empty]:enabled",
      );
      if (!button) return;
      consume(event);
      touch = event.pointerId;
      button.setPointerCapture(touch);
      begin("hold", current());
    };
    const touchEnd = (event: PointerEvent): void => {
      if (event.pointerId !== touch) return;
      touch = undefined;
      release(event.type === "pointerup");
    };
    const click = (event: MouseEvent): void => {
      if (
        isElement(event.target) &&
        event.target.closest(".meridian-composer__send-icon--regular") &&
        (value.snapshot().press?.kind === "dictation" || event.target.closest("[data-empty]"))
      )
        consume(event);
    };
    owner.addEventListener("keydown", keyDown, true);
    owner.addEventListener("keyup", keyUp, true);
    owner.addEventListener("blur", blur);
    owner.addEventListener("pagehide", blur);
    container.addEventListener("lostpointercapture", touchEnd, true);
    container.addEventListener("pointerdown", touchStart, true);
    container.addEventListener("pointerup", touchEnd, true);
    container.addEventListener("pointercancel", touchEnd, true);
    container.addEventListener("click", click, true);
    return () => {
      blur();
      owner.removeEventListener("keydown", keyDown, true);
      owner.removeEventListener("keyup", keyUp, true);
      owner.removeEventListener("blur", blur);
      owner.removeEventListener("pagehide", blur);
      container.removeEventListener("lostpointercapture", touchEnd, true);
      container.removeEventListener("pointerdown", touchStart, true);
      container.removeEventListener("pointerup", touchEnd, true);
      container.removeEventListener("pointercancel", touchEnd, true);
      container.removeEventListener("click", click, true);
    };
  }, [
    region,
    active,
    value,
    kind,
    composer,
    binding,
    providerName,
    ready,
    owner,
    mode,
    clock,
    caret,
    draftStore,
    key,
    sessionId,
    destination,
  ]);
  if (!active || !state || !kind || !ready) return undefined;
  const { press, committed, interim } = state;
  const locked = press?.composer === composer && press.kind === "dictation";
  const insertion = locked ? press.insert : undefined;
  const placeholder =
    state.listening === "tap"
      ? "Tap Space to stop"
      : mode === "tap"
        ? "Tap Space to talk"
        : "Hold Space to talk";
  const spoken = insertion ? insertSpeech(insertion, committed, interim) : undefined;
  return {
    placeholder,
    locked,
    heard: kind === "call" ? interim : "",
    ...(spoken === undefined ? {} : { preview: spoken }),
  };
}
