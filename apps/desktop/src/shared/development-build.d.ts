// Vite's own build signals, which main and the renderer both read. Vite substitutes each member
// with a literal at build time, so a branch on one is folded out of every build it is false in.

interface ImportMetaEnv {
  /** Vite's development-mode flag: `true` only under `electron-vite dev`. */
  readonly DEV: boolean;
  /** Local development only. Set to 1 to report transcript render timings in DevTools. */
  readonly RENDERER_VITE_TRANSCRIPT_TIMINGS?: string;
  /** Vite's production-mode flag. */
  readonly PROD: boolean;
}

interface ImportMeta {
  readonly env: ImportMetaEnv;
}
