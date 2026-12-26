import { movedRowIndex } from "#renderer/hooks/useWindowedRovingIndex.js";
import { isVisibleKeyTarget } from "#renderer/lib/editable-target.js";

/** One tab stop per row. Left and Right reach its visible actions without entering a menu. */
export function moveWithinRow(
  event: React.KeyboardEvent<HTMLElement>,
  selector = ":scope > button",
): void {
  if (
    event.defaultPrevented ||
    event.nativeEvent.isComposing ||
    event.ctrlKey ||
    event.altKey ||
    event.metaKey ||
    event.shiftKey ||
    (event.key !== "ArrowRight" && event.key !== "ArrowLeft")
  )
    return;
  const buttons = [...event.currentTarget.querySelectorAll<HTMLButtonElement>(selector)].filter(
    (button) =>
      !button.disabled &&
      button.getAttribute("aria-disabled") !== "true" &&
      isVisibleKeyTarget(button),
  );
  const from = buttons.findIndex((button) => button === event.target);
  if (from < 0) return;
  const direction = event.key === "ArrowRight" ? "next" : "previous";
  event.preventDefault();
  buttons[movedRowIndex(direction, from, buttons.length, false)]?.focus({ preventScroll: true });
}
