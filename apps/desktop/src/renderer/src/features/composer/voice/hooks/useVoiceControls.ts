import { isElement } from "@floating-ui/utils/dom";
import { useCallback, useEffect, useLayoutEffect, useId } from "react";
import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { VOICE_HOLD_HINT, VOICE_TAP_HINT } from "@ai-sidekicks/contracts/transcript/search";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import { draftLineIn } from "../../draft-line/caret.js";
import { composerDraftKey } from "../../draft-line/draft-key.js";
import type { DraftLineCaret } from "../../draft-line/send/controller-contract.js";
import type { SpeechPress, SpokenInsertion } from "#renderer/services/voice/controller.js";
import { insertSpeech } from "../words.js";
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
    readonly toggleVoice: React.RefObject<(() => void) | undefined>;
    readonly caret: DraftLineCaret;
  },
): SpeechLine | undefined {
  const { sessionId, bridge, region, draftStore, caret, toggleVoice } = props;
  const { value, state, active, kind, mode, binding, ready, resolving } = useVoice(
    bridge,
    sessionId,
  );
  const { isFocused } = useSessionViews();
  const composer = useId();
  const owner = useOwnerWindow();
  const clock = useClock();
  const destination = useLatestRef({ sessionId, draftStore, binding, isFocused });
  const key = composerDraftKey(sessionId);

  const cancelPress = useCallback(() => {
    const press = value?.snapshot().press;
    if (press?.composer === composer) value?.cancel(press);
  }, [value, composer]);
  // Disconnect even a draining worklet before the next session or sign-in can paint.
  useLayoutEffect(() => cancelPress, [cancelPress, sessionId, binding, isFocused, active, kind]);

  useEffect(() => {
    const container = region.current;
    if (!container || !value) return;
    const line = draftLineIn(container);
    if (!line) return;
    if (active && !resolving) value.checkBinding(sessionId, binding);
    if (!kind || !active || !ready || !binding || !isFocused) {
      const dismiss = (): void => value.dismiss(sessionId);
      line.addEventListener("input", dismiss);
      return () => line.removeEventListener("input", dismiss);
    }
    let first: SpokenInsertion | undefined;
    let touch: { pointerId: number; press: SpeechPress | undefined } | undefined;
    let held: SpeechPress | undefined;
    let escaped = false;
    let touched = false;
    let mounted = true;
    const current = (): SpokenInsertion => ({
      text: draftStore.read(key)?.text ?? "",
      start: line.selectionStart,
      end: line.selectionEnd,
    });
    const begin = (picked: VoiceMode, insert: SpokenInsertion): SpeechPress | undefined => {
      const here = () =>
        mounted &&
        line.isConnected &&
        !container.inert &&
        destination.current.isFocused &&
        destination.current.sessionId === sessionId &&
        destination.current.draftStore === draftStore &&
        destination.current.binding === binding;
      if (
        value.snapshot().press ||
        !here() ||
        !owner.document.hasFocus() ||
        value.kindFor(sessionId) !== kind
      )
        return undefined;
      value.silence(sessionId);
      const original = draftStore.read(key);
      const press: SpeechPress = {
        binding,
        composer,
        clock,
        kind,
        sessionId,
        mode: picked,
        insert,
        isCurrent: () =>
          here() &&
          (kind === "call" ? owner.document.hasFocus() : draftStore.read(key) === original),
        commit: (words) => {
          if (!here() || kind !== "dictation") return;
          const now = draftStore.read(key);
          let { start, end } = insert;
          if (now !== original) {
            if (!words || !now || !original || now.text === original.text) return;
            // Keep material added around the original line. A cleared or replaced line
            // cannot receive a late recording, even in the same session.
            const offset = now.text.indexOf(original.text);
            if (offset < 0 || offset !== now.text.lastIndexOf(original.text)) return;
            start += offset;
            end += offset;
          }
          if (words) {
            const { before, text } = insertSpeech({ text: now?.text ?? "", start, end }, words, "");
            draftStore.write(key, text);
            start = before.length;
            end = start;
          }
          const updated = draftStore.read(key);
          caret.place(() =>
            here() && draftStore.read(key) === updated && owner.document.hasFocus()
              ? {
                  selectionStart: start,
                  selectionEnd: end,
                  textLength: updated?.text.length ?? 0,
                }
              : undefined,
          );
        },
      };
      value.begin(press);
      return press;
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
        if (!event.repeat && press) value.cancel(press);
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
        if (press.kind === "call" && !held && line.value !== "") return;
        consume(event);
        if (press.mode === "tap" && !event.repeat) value.stop(press);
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
        first = current();
        return;
      }
      if (!first) return;
      consume(event);
      const starting = first;
      first = undefined;
      const ordinary =
        starting.text.slice(0, starting.start) + " " + starting.text.slice(starting.end);
      if (
        line.value !== ordinary ||
        draftStore.read(key)?.text !== ordinary ||
        line.selectionStart !== starting.start + 1 ||
        line.selectionEnd !== line.selectionStart
      )
        return;
      draftStore.write(key, starting.text);
      if (kind === "call") {
        const restored = draftStore.read(key);
        caret.place(() =>
          mounted && draftStore.read(key) === restored && owner.document.activeElement === line
            ? {
                selectionStart: starting.start,
                selectionEnd: starting.end,
                textLength: starting.text.length,
              }
            : undefined,
        );
      }
      held = begin("hold", starting);
    };
    const blur = (): void => {
      escaped = false;
      held = undefined;
      first = undefined;
      touch = undefined;
      cancelPress();
    };
    const keyUp = (event: KeyboardEvent): void => {
      if (!event.isTrusted) return;
      if (event.key === "Escape") escaped = false;
      if (event.code === "Space" || event.key === " ") {
        // A hold can finish at its limit before the key or pointer comes up.
        if (held) value.stop(held);
        held = undefined;
        first = undefined;
      }
    };
    const touchStart = (event: PointerEvent): void => {
      touched = false;
      if (
        isElement(event.target) &&
        event.target.closest(".meridian-composer__send-icon--regular") &&
        value.snapshot().press?.kind === "dictation"
      ) {
        consume(event);
        return;
      }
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
      if (!button?.isConnected) return;
      consume(event);
      touched = true;
      first = undefined;
      button.setPointerCapture(event.pointerId);
      touch = { pointerId: event.pointerId, press: begin("hold", current()) };
    };
    const touchEnd = (event: PointerEvent): void => {
      if (!touch || event.pointerId !== touch.pointerId) return;
      const { press } = touch;
      touch = undefined;
      if (!press) return;
      if (event.type === "pointerup") value.stop(press);
      else value.cancel(press);
    };
    const click = (event: MouseEvent): void => {
      if (
        isElement(event.target) &&
        event.target.closest(".meridian-composer__send-icon--regular") &&
        ((touched && event.detail > 0) ||
          value.snapshot().press?.kind === "dictation" ||
          event.target.closest("[data-empty]"))
      )
        consume(event);
      touched = false;
    };
    toggleVoice.current = () => {
      const press = value.snapshot().press;
      if (!press) begin(mode, current());
      else if (press.composer === composer) value.stop(press);
    };
    const leave = (event: FocusEvent): void => {
      if (
        isElement(event.relatedTarget) &&
        container.contains(event.relatedTarget) &&
        (event.relatedTarget === line || event.relatedTarget.closest(".meridian-composer-voice"))
      )
        return;
      blur();
    };
    container.addEventListener("focusout", leave);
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
      mounted = false;
      toggleVoice.current = undefined;
      blur();
      container.removeEventListener("focusout", leave);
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
    cancelPress,
    binding,
    resolving,
    isFocused,
    toggleVoice,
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
    state.listening === "draining"
      ? "Press Escape to cancel"
      : state.listening === "tap"
        ? "Tap Space to stop"
        : mode === "tap"
          ? VOICE_TAP_HINT
          : VOICE_HOLD_HINT;
  const spoken = insertion ? insertSpeech(insertion, committed, interim) : undefined;
  return {
    placeholder,
    locked,
    heard: kind === "call" ? interim : "",
    ...(spoken === undefined ? {} : { preview: spoken }),
  };
}
