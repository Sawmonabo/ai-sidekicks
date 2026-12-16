/** Read a level in shared words and leave a new level as the provider gave it. */
export function effortWord(level: string): string {
  return level === "xhigh" ? "extra high" : level;
}
