// The last segment of a path as the service sent it, on either separator, so a file or folder is
// named by its own name whichever system spelled the path.

/** The last segment of `path` on either separator, any trailing separator aside. */
export function lastPathSegment(path: string): string {
  const trimmed = path.replace(/[/\\]+$/, "");
  return trimmed.slice(Math.max(trimmed.lastIndexOf("/"), trimmed.lastIndexOf("\\")) + 1);
}
