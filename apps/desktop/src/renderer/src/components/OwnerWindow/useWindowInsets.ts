import { useLayoutEffect, useState } from "react";
import type { WindowInsetsContext } from "./context.js";

/** Base UI already follows the visual viewport. Fixed surfaces need the keyboard offset too. */
export function useWindowInsets(owner: Window): React.ContextType<typeof WindowInsetsContext> {
  const [insets, setInsets] = useState({ top: 0, bottom: 0, isKeyboardVisible: false });
  useLayoutEffect(() => {
    const root = owner.document.documentElement;
    const viewport = owner.visualViewport;
    const capabilities: Navigator & {
      readonly virtualKeyboard?: EventTarget & { readonly boundingRect: DOMRectReadOnly };
    } = owner.navigator;
    const keyboard = capabilities.virtualKeyboard;
    const update = (): void => {
      // Leave pinch zoom to the browser. Only an unscaled viewport can resize the layout.
      const visible = viewport?.scale === 1 ? viewport : undefined;
      const top = Math.max(0, visible?.offsetTop ?? 0);
      const keyboardBox = keyboard?.boundingRect;
      const hasKeyboardBox = keyboardBox !== undefined && keyboardBox.height > 0;
      const keyboardTop = hasKeyboardBox ? keyboardBox.top : owner.innerHeight;
      const bottom = Math.max(
        0,
        owner.innerHeight - (visible?.height ?? owner.innerHeight) - top,
        owner.innerHeight - keyboardTop,
      );
      // A keyboard can pan the visual viewport as well as shorten it. Resizing
      // the window with a hardware keyboard changes both heights together.
      const isKeyboardVisible =
        owner.document.hasFocus() &&
        (hasKeyboardBox ||
          (visible !== undefined && Math.round(visible.height) < owner.innerHeight));
      for (const [name, size] of [
        ["--meridian-unseen-above", top],
        ["--meridian-unseen-below", bottom],
      ] as const) {
        if (size > 0) root.style.setProperty(name, String(size) + "px");
        else root.style.removeProperty(name);
      }
      const style = owner.getComputedStyle(root);
      const safeTop = Number.parseFloat(style.getPropertyValue("--meridian-safe-top")) || 0;
      const safeBottom = Number.parseFloat(style.getPropertyValue("--meridian-safe-bottom")) || 0;
      setInsets((current) =>
        current.top === safeTop &&
        current.bottom === safeBottom &&
        current.isKeyboardVisible === isKeyboardVisible
          ? current
          : { top: safeTop, bottom: safeBottom, isKeyboardVisible },
      );
    };
    update();
    owner.addEventListener("resize", update);
    owner.addEventListener("focus", update);
    owner.addEventListener("blur", update);
    keyboard?.addEventListener("geometrychange", update);
    viewport?.addEventListener("resize", update);
    viewport?.addEventListener("scroll", update);
    return () => {
      owner.removeEventListener("resize", update);
      owner.removeEventListener("focus", update);
      owner.removeEventListener("blur", update);
      keyboard?.removeEventListener("geometrychange", update);
      viewport?.removeEventListener("resize", update);
      viewport?.removeEventListener("scroll", update);
      root.style.removeProperty("--meridian-unseen-above");
      root.style.removeProperty("--meridian-unseen-below");
    };
  }, [owner]);
  return insets;
}
