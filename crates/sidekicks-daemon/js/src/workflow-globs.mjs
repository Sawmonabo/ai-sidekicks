import picomatch from "picomatch/posix.js";

// The watcher passes paths relative to its root with separators normalized to slash.
globalThis.selectPaths = (patterns, paths) => {
  const matches = picomatch(patterns, { debug: true });
  return paths.map((path) => matches(path));
};
