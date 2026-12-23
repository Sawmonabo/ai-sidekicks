set -eu
exec 2>&1
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export PATH
umask 077
unset CDPATH
uid=$(id -u)
gid=$(id -g)
check_directory() {
    [ -d "$1" ] && [ ! -L "$1" ] && [ "$(cd -P "$1" && pwd -P)" = "$1" ] || {
        echo "The WSL runtime path must be a physical directory: $1"
        exit 1
    }
}
check_private() {
    check_directory "$1"
    [ "$(stat -c '%u:%a' "$1")" = "$uid:700" ] || {
        echo "The WSL storage folder must belong to the user and have mode 700: $1"
        exit 1
    }
}
# The login home can already contain a standalone Linux installation. Only an explicit
# Windows ownership marker can select that location. Never choose between two claims.
resolve_profile() {
    login=${1:-$HOME}
    home=$login
    if [ -z "$1" ]; then
        check_directory "$login"
        shared=$login/$2/.windows-owner
        separate=$login$4/$2/.windows-owner
        # A second erase can find the recorded home without its ownership marker.
        if [ -e "$shared" ] || [ -L "$shared" ] ||
            { [ "$5" = remove ] && [ "$3" = "$login" ]; }; then
            if [ -e "$separate" ] || [ -L "$separate" ]; then
                echo "Two Windows installations claim this distribution."
                exit 1
            fi
        else
            home=$login$4
        fi
    fi
    if [ -n "$3" ] && [ "$home" != "$3" ]; then
        echo "The WSL installation changed homes."
        exit 1
    fi
    data=$home/$2
}
# A retry after erasure can find only the folders deliberately kept. Do not adopt
# another service's data by adding a Windows ownership marker to it.
only_preserved_folders() {
    for entry in "$data"/* "$data"/.[!.]* "$data"/..?*; do
        [ -e "$entry" ] || [ -L "$entry" ] || continue
        case "${entry##*/}" in
            "$1"|projects|worktrees|.windows-owner) continue ;;
        esac
        return 1
    done
    return 0
}
check_unowned() {
    only_preserved_folders "$1" || { echo "Cannot verify who owns $data."; exit 1; }
}
check_owner() {
    [ -f "$data/.windows-owner" ] && [ ! -L "$data/.windows-owner" ] &&
        [ "$(cat "$data/.windows-owner")" = "$1" ] || {
        echo "Another installation owns $data."
        exit 1
    }
}
describe_profile() {
    library=glibc
    # A glibc distribution can also have the musl development tools installed.
    if ! getconf GNU_LIBC_VERSION >/dev/null 2>&1; then
        for loader in /lib/ld-musl-*.so.1; do
            if [ -e "$loader" ]; then library=musl; fi
        done
    fi
    printf '%s\0%s\0%s\0%s\0%s\0' "$home" "$uid" "$gid" "$library" "$1"
}
# Refuse even a bind mount of the same filesystem before descending into a tree.
check_no_mounts() {
    # Linux escapes spaces in mountinfo. Profile paths cannot contain control bytes or backslashes.
    escaped=$(printf '%s' "$1" | sed 's/ /\\040/g')
    found=no
    while read -r _ _ _ _ point _; do
        found=yes
        case "$point" in
            "$escaped"|"$escaped"/*) echo "A filesystem is still mounted in $1."; exit 1 ;;
        esac
    done < /proc/self/mountinfo
    [ "$found" = yes ] || exit 1
}
owned_runtime() {
    digest=${1#"$runtime/sha256-"}
    [ "$1" != "$digest" ] || return 1
    case "$digest" in *[!0-9a-f]*) return 1 ;; esac
    [ "${#digest}" = 64 ] && [ -f "$1/.bundle-digest" ] &&
        [ ! -L "$1/.bundle-digest" ] && [ "$(cat "$1/.bundle-digest")" = "$digest" ]
}
owns_command() {
    [ -L "$1" ] || return 1
    target=$(readlink "$1") || exit 1
    folder=${target%/bin/sidekicks}
    [ "$target" != "$folder" ] && [ ! -L "$folder" ] && owned_runtime "$folder"
}
prune_runtimes() {
    check_private "$runtime"
    check_no_mounts "$runtime"
    for older in "$runtime"/sha256-*; do
        [ "$older" != "$1" ] && [ "$older" != "$2" ] || continue
        if [ ! -d "$older" ] || [ -L "$older" ] || ! owned_runtime "$older"; then continue; fi
        check_directory "$older/bin"
        rm -f "$older/bin/sidekicks" "$older/bin/sidekicks-daemon" \
            "$older/bin/libgcc_s.so.1" "$older/bin/libpdfium.so" "$older/bin/pdfium-notices.txt" \
            "$older/.bundle-digest"
        if [ -z "$(ls -A "$older/bin")" ]; then rmdir "$older/bin"; fi
        if [ -z "$(ls -A "$older")" ]; then rmdir "$older"; fi
    done
}
