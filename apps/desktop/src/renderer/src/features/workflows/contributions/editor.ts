/** The builder's window-local acts and their default chords. */
export const EDITOR_ACTS = [
  { id: "save", title: "Save workflow", chord: "$mod+KeyS" },
  { id: "undo", title: "Undo workflow edit", chord: "$mod+KeyZ" },
  { id: "redo", title: "Redo workflow edit", chord: "$mod+Shift+KeyZ" },
  { id: "left", title: "Move node left", chord: "ArrowLeft", x: -1, y: 0 },
  { id: "right", title: "Move node right", chord: "ArrowRight", x: 1, y: 0 },
  { id: "up", title: "Move node up", chord: "ArrowUp", x: 0, y: -1 },
  { id: "down", title: "Move node down", chord: "ArrowDown", x: 0, y: 1 },
  { id: "farLeft", title: "Move node four steps left", chord: "Shift+ArrowLeft", x: -4, y: 0 },
  { id: "farRight", title: "Move node four steps right", chord: "Shift+ArrowRight", x: 4, y: 0 },
  { id: "farUp", title: "Move node four steps up", chord: "Shift+ArrowUp", x: 0, y: -4 },
  { id: "farDown", title: "Move node four steps down", chord: "Shift+ArrowDown", x: 0, y: 4 },
] as const;

/** Each builder action targets only the currently open editor. */
export type EditorAct = (typeof EDITOR_ACTS)[number];
