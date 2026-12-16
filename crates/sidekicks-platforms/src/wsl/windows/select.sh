set -eu
exec 2>&1
PATH=/usr/bin:/bin
export PATH
umask 077
home=$1
destination=$2
previous=$3
runtime=$(dirname "$destination")
check_directory() {
    [ -d "$1" ] && [ ! -L "$1" ] && [ "$(cd -P "$1" && pwd -P)" = "$1" ] || {
        echo "The WSL runtime path must be a physical directory: $1"
        exit 1
    }
}
check_directory "$destination"
check_directory "$destination/bin"
for directory in "$home/.local" "$home/.local/bin"; do
    [ -d "$directory" ] || mkdir "$directory"
    check_directory "$directory"
done
# Reclaim only files owned by a previously staged payload. Keep unknown contents intact.
for older in "$runtime"/sha256-*; do
    [ "$older" != "$destination" ] && [ "$older" != "$previous" ] || continue
    [ -d "$older" ] && [ ! -L "$older" ] || continue
    [ -f "$older/.bundle-digest" ] && [ ! -L "$older/.bundle-digest" ] || continue
    [ "$older" = "$runtime/sha256-$(cat "$older/.bundle-digest")" ] || continue
    check_directory "$older/bin"
    rm -f "$older/bin/sidekicks" "$older/bin/sidekicks-daemon" \
        "$older/bin/libgcc_s.so.1" "$older/bin/libpdfium.so" "$older/.bundle-digest"
    if [ -z "$(ls -A "$older/bin")" ]; then rmdir "$older/bin"; fi
    if [ -z "$(ls -A "$older")" ]; then rmdir "$older"; fi
done
link=$home/.local/bin/sidekicks
if [ -L "$link" ]; then
    case "$(readlink "$link")" in
        "$destination/bin/sidekicks") exit 0 ;;
        "$runtime"/sha256-*/bin/sidekicks) ;;
        *) echo "Another program owns $link"; exit 1 ;;
    esac
elif [ -e "$link" ]; then
    echo "Another program owns $link"
    exit 1
fi
ln -sfn "$destination/bin/sidekicks" "$link"
