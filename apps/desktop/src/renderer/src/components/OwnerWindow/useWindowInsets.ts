import { useLayoutEffect, useState } from "react";
import type { WindowInsetsContext } from "./context.js";

/** Base UI already follows the visual viewport. Fixed surfaces need the keyboard offset too. */
export function useWindowInsets(owner: Window): React.ContextType<typeof WindowInsetsContext> {
  const [insets, setInsets] = useState({ top: 0, bottom: 0 });
  useLayoutEffect(() => {
    const root = owner.document.documentElement;
    const viewport = owner.visualViewport;
    const update = (): void => {
      // Leave pinch zoom to the browser. Only an unscaled viewport can resize the layout.
      const visible = viewport?.scale === 1 ? viewport : undefined;
      const top = Math.max(0, visible?.offsetTop ?? 0);
      const bottom = Math.max(0, owner.innerHeight - (visible?.height ?? owner.innerHeight) - top);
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
        current.top === safeTop && current.bottom === safeBottom
          ? current
          : { top: safeTop, bottom: safeBottom },
      );
    };
    update();
    owner.addEventListener("resize", update);
    viewport?.addEventListener("resize", update);
    viewport?.addEventListener("scroll", update);
    return () => {
      owner.removeEventListener("resize", update);
      viewport?.removeEventListener("resize", update);
      viewport?.removeEventListener("scroll", update);
      root.style.removeProperty("--meridian-unseen-above");
      root.style.removeProperty("--meridian-unseen-below");
    };
  }, [owner]);
  return insets;
}
