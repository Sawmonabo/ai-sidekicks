# Sourced by from-wsl.sh after setup. Build both services from the same revision. The Windows
# desktop gets its own native modules and a WSL guest, leaving the Linux Electron tree usable.
if [[ ! -s pnpm-lock.yaml ]]; then
  echo "The Windows desktop build requires a nonempty pnpm-lock.yaml." >&2
  exit 1
fi
pnpm run build:desktop
(
  source "$scratch/toolchain.sh"
  mbx build --locked -p sidekicks-daemon -p sidekicks-cli --target "$target"
  pnpm --filter @ai-sidekicks/client-sdk run build --target "$target" --output-dir "$scratch/addon"
)

stage="$scratch/desktop"
app="$stage/apps/desktop"
bin="$stage/target/debug"
mkdir -p "$app/out" "$bin"
cp "target/$target/debug/"{sidekicks,sidekicks-daemon}.exe "$bin/"
node tools/runtime.mjs --target win-x64 --folder "$bin"
node tools/runtime.mjs --wsl-output "$bin"

# The Linux install can skip Windows-only optional packages. Fetch missing ones from the lockfile.
pnpm --config.os=win32 --config.inject-workspace-packages=true --config.node-linker=hoisted \
  --config.lockfile-dir="$PWD" --config.shared-workspace-lockfile=true \
  --config.force-legacy-deploy=false \
  --filter @ai-sidekicks/desktop --prefer-offline --prod --ignore-scripts \
  deploy "$scratch/production"
cp -R apps/desktop/{package.json,resources} "$app/"
cp -R apps/desktop/out/{main,preload,renderer,third-party-notices} "$app/out/"
# Omit pnpm's private metadata and the Linux command symlinks in .bin.
mkdir "$app/node_modules"
mv "$scratch/production/node_modules/"* "$app/node_modules/"
find "$app/node_modules" -type l -path '*/node_modules/.bin/*' -delete
client="$app/node_modules/@ai-sidekicks/client-sdk"
# Keep the Linux addon and its loader out of the Windows copy.
mv "$client" "$scratch/host-client"
mkdir "$client"
cp crates/sidekicks-client-addon/js/package.json "$scratch/addon/"{index.js,index.d.ts,client-sdk.win32-x64-msvc.node} "$client/"
for file in notify-status/notify-status.win32-x64-msvc.node \
            @koromix/koffi-win32-x64/{index.js,win32_x64/koffi.node}; do
  if [[ ! -s "$app/node_modules/$file" ]]; then
    echo "Missing Windows module file: $file" >&2
    exit 1
  fi
done

# Use the version and checksums installed from the lockfile. Keep the Windows copy separate
# from the Linux Electron installation used by the renderer and the WSLg build.
electron=./apps/desktop/node_modules/electron
version=$(node -p "require('$electron/package.json').version")
archive="electron-v$version-win32-x64.zip"
digest=$(node -p "require('$electron/checksums.json')[process.argv[1]]" "$archive")
installed="$cache/electron"
if [[ ! -s "$installed/electron.exe" || ! -f "$installed/checksum" ||
      $(<"$installed/checksum") != "$digest" ]]; then
  curl -qfsSL --retry 3 -o "$scratch/$archive" \
    "https://github.com/electron/electron/releases/download/v$version/$archive"
  (cd "$scratch" && printf '%s  %s\n' "$digest" "$archive" | sha256sum --check --strict -)
  unzip -q "$scratch/$archive" -d "$scratch/electron"
  printf '%s\n' "$digest" >"$scratch/electron/checksum"
  if [[ -d "$installed" ]]; then mv "$installed" "$scratch/old-electron"; fi
  mv "$scratch/electron" "$installed"
fi
cp -al "$installed" "$stage/electron"
rm "$stage/electron/checksum"
pnpm --filter @ai-sidekicks/desktop windows:electron "$stage/electron" "$app"
cp tools/windows/shortcut.ps1 "$stage/"
if [[ -d "$cache/desktop" ]]; then mv "$cache/desktop" "$scratch/old-desktop"; fi
mv "$stage" "$cache/desktop"
echo "Windows desktop ready to copy from $cache/desktop to a local Windows drive."
