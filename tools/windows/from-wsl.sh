#!/usr/bin/env bash
# Prepare the Windows toolchain outside the Linux build environment. Nothing is installed as root.
set -euo pipefail
umask 077

action=$1
accept=$2
target=x86_64-pc-windows-msvc
cache="$PWD/.cache/windows"
requirements=tools/windows/requirements.txt
mkdir -p "$cache"
exec 9>"$cache/setup.lock"
flock 9
scratch=$(mktemp -d "$cache/work.XXXXXXXX")
trap 'rm -r -- "$scratch"' EXIT

# A developer accepts the terms once per checkout. Never accept them during an ordinary install.
if [[ ! -O "$cache/microsoft-license" ]]; then
  if [[ $accept != yes ]]; then
    echo 'cargo-xwin downloads the Microsoft SDK and C++ libraries under these terms'
    echo 'https://go.microsoft.com/fwlink/?LinkId=2086102'
    if [[ ! -t 0 ]]; then
      echo 'After reviewing the terms, pass --accept-microsoft-license to agree.' >&2
      exit 1
    fi
    read -r -p 'Do you accept these terms? [yes/no] ' accept
    [[ $accept == yes ]] || exit 1
  fi
  touch "$cache/microsoft-license"
fi

rustup target add "$target"
if [[ ! -x "$cache/tools/bin/python" ]]; then
  uv venv "$cache/tools"
fi
uv --no-cache pip install --link-mode copy --python "$cache/tools/bin/python" \
  --only-binary :all: --require-hashes -r "$requirements"
export PATH="$cache/tools/bin:$cache/llvm/usr/bin:$PATH"

# Prefer a complete host installation. Otherwise use the distribution's matching LLVM packages.
has_llvm() {
  local tool
  for tool in clang-cl lld-link llvm-lib llvm-rc llvm-ar; do
    command -v "$tool" >/dev/null || return 1
  done
  clang-cl --version >/dev/null 2>&1 && lld-link --version >/dev/null 2>&1
}
if ! has_llvm; then
  llvm=$(LC_ALL=C apt-cache depends clang | awk '/Depends: clang-[0-9]+$/ {sub(/clang-/, "", $2); print $2}')
  if [[ ! $llvm =~ ^[0-9]+$ ]]; then
    echo 'Install LLVM with clang-cl and lld, or refresh the Ubuntu package index.' >&2
    exit 1
  fi
  prefix="$cache/llvm/usr/lib/llvm-$llvm"
  export PATH="$prefix/bin:$PATH"
  export LD_LIBRARY_PATH="$cache/llvm/usr/lib/x86_64-linux-gnu${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  if ! has_llvm; then
    packages=("clang-$llvm" "libclang-cpp$llvm" "libclang-common-$llvm-dev" "lld-$llvm" "llvm-$llvm" libpfm4)
    if ! dpkg-query -W -f='${db:Status-Status}' "libllvm$llvm" 2>/dev/null | grep -qx installed; then
      packages+=("libllvm$llvm")
    fi
    (cd "$scratch" && apt-get download "${packages[@]}")
  fi
fi
if ! command -v nasm >/dev/null; then
  (cd "$scratch" && apt-get download nasm)
fi
for package in "$scratch"/*.deb; do
  if [[ -f $package ]]; then dpkg-deb -x "$package" "$cache/llvm"; fi
done
for tool in clang-cl lld-link llvm-ar llvm-rc llvm-lib nasm cmake ninja cargo-xwin; do
  command -v "$tool" >/dev/null || { echo "Missing Windows build tool $tool" >&2; exit 1; }
done

# The exported Cargo flags cannot encode spaces within a single library search path.
export XWIN_CACHE_DIR="$cache/sdk" XWIN_ARCH=x86_64
if [[ $XWIN_CACHE_DIR == *" "* ]]; then
  XWIN_CACHE_DIR="${XDG_CACHE_HOME:-$HOME/.cache}/ai-sidekicks/windows/$(printf %s "$PWD" | sha256sum | cut -d' ' -f1)"
  if [[ $XWIN_CACHE_DIR == *" "* ]]; then
    echo 'Set XDG_CACHE_HOME to a private directory with no spaces for the Windows SDK.' >&2
    exit 1
  fi
  echo "Windows SDK cache for this checkout: $XWIN_CACHE_DIR"
fi
cargo-xwin env --target "$target" >"$scratch/toolchain.sh"
# Keep the compiler flags scoped to Windows. Cargo itself still runs through mbx.
(
  source "$scratch/toolchain.sh"
  clang-cl --version
  lld-link --version
  for file in crt/include/vcruntime.h crt/lib/x86_64/vcruntime.lib sdk/include/um/windows.h \
              sdk/lib/um/x86_64/kernel32.lib sdk/lib/ucrt/x86_64/ucrt.lib; do
    if [[ ! -s "$XWIN_CACHE_DIR/xwin/$file" ]]; then
      echo "Incomplete SDK ($file). Clear $XWIN_CACHE_DIR and run setup again." >&2
      exit 1
    fi
  done
)
echo "Windows development tools ready for $target."
if [[ $action == build ]]; then
  source tools/windows/desktop.sh
fi
