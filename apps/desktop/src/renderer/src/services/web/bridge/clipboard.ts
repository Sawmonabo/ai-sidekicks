import type { ClipboardContent } from "#shared/preload-api.js";

/** Browser clipboard writes are atomic. Pass all available flavors to one ClipboardItem. */
export async function copyContent(content: ClipboardContent): Promise<void> {
  if ("text" in content && content.html === undefined) {
    await navigator.clipboard.writeText(content.text);
    return;
  }
  const flavors: Record<string, Blob> = {};
  if ("png" in content) flavors["image/png"] = new Blob([content.png], { type: "image/png" });
  else {
    flavors["text/plain"] = new Blob([content.text], { type: "text/plain" });
    if (content.html !== undefined)
      flavors["text/html"] = new Blob([content.html], { type: "text/html" });
  }
  await navigator.clipboard.write([new ClipboardItem(flavors)]);
}
