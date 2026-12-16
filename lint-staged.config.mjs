/** @type {import("lint-staged").Configuration} */
export default {
  "*.{ts,tsx,mts,cts,js,mjs,cjs,jsx}": [
    "eslint --fix --cache --no-warn-ignored",
    "prettier --write",
  ],
  "*.{json,json5,md,yml,yaml,css,scss}": ["prettier --write"],
  "crates/**/*.rs": ["rustfmt"],
  "*.toml": ["tombi format"],
};
