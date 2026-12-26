import { bindWindowOrder, type FrontmostWindow } from "./bind.js";

const GW_HWNDNEXT = 2;
const DWMWA_CLOAKED = 14;
// A changing stack can cycle or grow while walking it.
const MAX_WINDOWS = 4096;

/** Walk top-level HWNDs in Z order. Windows cloaked by the shell can still report visible. */
export const frontmostWindow: FrontmostWindow = bindWindowOrder(({ load }) => {
  const user = load("user32.dll");
  const dwm = load("dwmapi.dll");
  const top: (parent: number) => number | bigint = user.func(
    "uintptr_t __stdcall GetTopWindow(uintptr_t)",
  );
  const next: (window: number | bigint, command: number) => number | bigint = user.func(
    "uintptr_t __stdcall GetWindow(uintptr_t, unsigned int)",
  );
  const visible: (window: number | bigint) => number = user.func(
    "int __stdcall IsWindowVisible(uintptr_t)",
  );
  const attribute: (
    window: number | bigint,
    key: number,
    value: Uint32Array,
    size: number,
  ) => number = dwm.func(
    "int32_t __stdcall DwmGetWindowAttribute(uintptr_t, uint32_t, void *, uint32_t)",
  );

  return (candidates) => {
    const seen = new Set<number>();
    let remaining = candidates.size;
    for (
      let window = top(0);
      window && seen.size < MAX_WINDOWS;
      window = next(window, GW_HWNDNEXT)
    ) {
      const id = Number(window);
      if (seen.has(id)) break;
      seen.add(id);
      if (!candidates.has(id)) continue;
      if (visible(window)) {
        const flags = new Uint32Array(1);
        if (attribute(window, DWMWA_CLOAKED, flags, flags.byteLength) !== 0) break;
        if (flags[0] === 0) return id;
      }
      remaining -= 1;
      if (remaining === 0) return null;
    }
    throw new Error("The window stack changed during the drag.");
  };
});
