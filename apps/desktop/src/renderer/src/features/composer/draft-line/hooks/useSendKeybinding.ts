import { useEffect } from "react";
import { draftLineIn } from "../caret.js";

import { useLocalKeybinding } from "#renderer/registries/keybindings/hooks/useLocalKeybinding.js";

/** Let completions handle the draft first. Every key except Send retains its normal editing role. */
export function useSendKeybinding(
  region: React.RefObject<HTMLElement | null>,
  send: () => Promise<void>,
): void {
  const matches = useLocalKeybinding("composer.send");
  useEffect(() => {
    const element = region.current;
    if (element === null) {
      return undefined;
    }
    const onKeyDown = (event: KeyboardEvent): void => {
      const line = draftLineIn(element);
      if (!line || line.readOnly || event.target !== line || !matches(event)) return;
      event.preventDefault();
      if (!event.repeat) void send();
    };
    element.addEventListener("keydown", onKeyDown);
    return () => {
      element.removeEventListener("keydown", onKeyDown);
    };
  }, [region, send, matches]);
}
