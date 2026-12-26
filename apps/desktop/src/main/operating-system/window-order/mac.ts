import { bindWindowOrder, type FrontmostWindow } from "./bind.js";

const ON_SCREEN_ONLY = 1;

/** Core Graphics returns on-screen CGWindowIDs from front to back, without descriptions or images. */
export const frontmostWindow: FrontmostWindow = bindWindowOrder(({ load }) => {
  const graphics = load("/System/Library/Frameworks/CoreGraphics.framework/CoreGraphics");
  const foundation = load("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation");
  const windows: (options: number, relativeTo: number) => bigint | null = graphics.func(
    "void *CGWindowListCreate(uint32_t, uint32_t)",
  );
  const count: (list: bigint) => number | bigint = foundation.func("long CFArrayGetCount(void *)");
  // This CFArray holds window numbers in the pointer slots themselves.
  const idAt: (list: bigint, index: number) => number | bigint = foundation.func(
    "uintptr_t CFArrayGetValueAtIndex(void *, long)",
  );
  const release: (list: bigint) => void = foundation.func("void CFRelease(void *)");

  return (candidates) => {
    const list = windows(ON_SCREEN_ONLY, 0);
    if (!list) throw new Error("The window server is unavailable.");
    try {
      const length = Number(count(list));
      for (let index = 0; index < length; index += 1) {
        const id = Number(idAt(list, index));
        if (candidates.has(id)) return id;
      }
      return null;
    } finally {
      release(list);
    }
  };
});
