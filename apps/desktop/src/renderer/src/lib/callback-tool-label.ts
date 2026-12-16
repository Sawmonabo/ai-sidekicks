/** The picker and transcript display the tool's own label or its name in PascalCase. */
export function callbackToolLabel(name: string, label?: string): string {
  return (
    label ??
    name
      .split("_")
      .map((word) => word.charAt(0).toUpperCase() + word.slice(1))
      .join("")
  );
}
