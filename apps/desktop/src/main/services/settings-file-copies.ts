// The two files main keeps beside a settings file it owns (the keyboard map, the appearance
// record): the last good copy every write leaves, and the broken file moved aside before the copy
// is put back in its place.

/** Where the last good copy of the settings file at `filePath` is kept. */
export function lastGoodCopyPath(filePath: string): string {
  return `${filePath}.last-good`;
}

/** Where a broken settings file at `filePath` is kept once its last good copy is put back. */
export function brokenFilePath(filePath: string): string {
  return `${filePath}.bad`;
}
