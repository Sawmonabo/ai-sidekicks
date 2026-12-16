import { isElement } from "@floating-ui/utils/dom";
import { useEffect } from "react";
import type { VoiceMode } from "@ai-sidekicks/contracts/machine/settings";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { useBindComposerControls } from "#renderer/hooks/useComposerControls.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { settingsRoute, voiceControlId } from "#renderer/routing/readers.js";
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
  props: Pick<ComposerProps, "bridge" | "frameStore" | "draftStore"> & {
    readonly sessionId: SessionId;
    readonly region: React.RefObject<HTMLElement | null>;
    readonly send: () => Promise<void>;
    readonly caret: DraftLineCaret;
  },
): SpeechLine | undefined {
  const { sessionId, bridge, frameStore, region, draftStore, caret } = props;
  const { value, state, active, kind, mode, acquire } = useVoice(bridge, sessionId);
  const owner = useOwnerWindow();
  const clock = useClock();
  const destination = useLatestRef({ sessionId, send: props.send });
  const key = composerDraftKey(sessionId);
  useBindComposerControls({
    voice: {
      press: (argument) => {
        if (argument === "settings") {
          frameStore.navigate(settingsRoute("providers", kind && voiceControlId(kind)));
        } else if (
          argument === "" ||
          argument === "off" ||
          argument === "hold" ||
          argument === "tap"
        ) {
          acquire().command(sessionId, argument);
        } else return false;
        return true;
      },
    },
  });

  useEffect(() => {
    const container = region.current;
    if (!container || !value) return;
    const line = draftLineIn(container);
    if (!line) return;
    if (!kind || !active) {
      const dismiss = (): void => value.dismiss(sessionId);
      line.addEventListener("input", dismiss);
      return () => line.removeEventListener("input", dismiss);
    }
    let first: SpokenInsertion | undefined;
    let touch: number | undefined;
    let held = false;
    const current = (): SpokenInsertion => ({
      text: draftStore.read(key)?.text ?? "",
      start: line.selectionStart,
      end: line.selectionEnd,
    });
    const begin = (picked: VoiceMode, insert: SpokenInsertion): void => {
      if (value.snapshot().press) return;
      value.silence(sessionId);
      draftStore.write(key, insert.text);
      value.begin({
        owner,
        clock,
        kind,
        sessionId,
        mode: picked,
        insert,
        commit: (words) => {
          const here = container.isConnected && destination.current.sessionId === sessionId;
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
          if (!changed && hasThreeWords(text)) void destination.current.send();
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
      if (reading.sessionId !== sessionId || event.isComposing) return;
      const press = reading.press;
      if (event.key === "Escape" && press?.owner === owner) {
        consume(event);
        first = undefined;
        value.cancel();
        return;
      }
      if (event.target !== line) return;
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
        if (press.mode === "tap" && !event.repeat) value.stop();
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
    const release = (): void => {
      held = false;
      first = undefined;
      const press = value.snapshot().press;
      if (press?.owner === owner && press.sessionId === sessionId && press.mode === "hold")
        value.stop();
    };
    const keyUp = (event: KeyboardEvent): void => {
      if (event.key === " " && touch === undefined) release();
    };
    const touchStart = (event: PointerEvent): void => {
      if (event.pointerType !== "touch" || !event.isPrimary || !isElement(event.target)) return;
      const button = event.target.closest(".meridian-composer__send-icon[data-empty]");
      if (!button) return;
      consume(event);
      touch = event.pointerId;
      button.setPointerCapture(touch);
      begin("hold", current());
    };
    const touchEnd = (event: PointerEvent): void => {
      if (event.pointerId !== touch) return;
      touch = undefined;
      release();
    };
    const click = (event: MouseEvent): void => {
      if (
        isElement(event.target) &&
        event.target.closest(".meridian-composer__send-icon") &&
        (value.snapshot().press?.kind === "dictation" || event.target.closest("[data-empty]"))
      )
        consume(event);
    };
    owner.addEventListener("keydown", keyDown, true);
    owner.addEventListener("keyup", keyUp, true);
    owner.addEventListener("blur", release);
    container.addEventListener("pointerdown", touchStart, true);
    container.addEventListener("pointerup", touchEnd, true);
    container.addEventListener("pointercancel", touchEnd, true);
    container.addEventListener("click", click, true);
    return () => {
      release();
      if (value.snapshot().press?.owner === owner && value.snapshot().sessionId === sessionId)
        value.stop();
      owner.removeEventListener("keydown", keyDown, true);
      owner.removeEventListener("keyup", keyUp, true);
      owner.removeEventListener("blur", release);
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
    owner,
    mode,
    clock,
    caret,
    draftStore,
    key,
    sessionId,
    destination,
  ]);
  if (!active || !state) return undefined;
  const { press, committed, interim } = state;
  const locked = press?.owner === owner && press.kind === "dictation";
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
