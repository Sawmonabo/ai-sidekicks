destination=$1
archive=$2
digest=$3
library=$4
runtime=${destination%/*}
check_private "$runtime"
check_no_mounts "$runtime"
stage=
cleanup() {
    # The only removable folder here is the temporary one reserved for this copy.
    if [ -n "$stage" ]; then
        rm -rf -- "$stage"
    fi
}
trap cleanup EXIT
trap 'exit 1' HUP INT TERM
check_files() {
    check_private "$1"
    check_directory "$1/bin"
    for file in sidekicks sidekicks-daemon; do
        [ -f "$1/bin/$file" ] && [ -x "$1/bin/$file" ] && [ ! -L "$1/bin/$file" ] || return 1
    done
    for file in libpdfium.so pdfium-notices.txt libgcc_s.so.1; do
        if [ "$file" = libgcc_s.so.1 ] && [ "$library" != musl ]; then continue; fi
        [ -f "$1/bin/$file" ] && [ -s "$1/bin/$file" ] &&
            [ ! -L "$1/bin/$file" ] || return 1
    done
}
if [ "$#" -eq 5 ]; then
    check_private "$5"
    prefix=$destination.stage.
    suffix=${5#"$prefix"}
    [ "$suffix" != "$5" ] || exit 1
    case "$suffix" in ''|*[!A-Za-z0-9]*) exit 1 ;; esac
    [ -f "$5/bundle.tar.gz" ] && [ ! -L "$5/bundle.tar.gz" ] || exit 1
    stage=$5
fi
if [ ! -e "$destination" ] && [ ! -L "$destination" ]; then
    if [ -z "$archive" ]; then
        echo "The previous runtime is no longer installed."
        exit 1
    fi
    if [ -z "$stage" ]; then
        stage=$(mktemp -d "$destination.stage.XXXXXXXX")
        if ! translated=$(wslpath -u "$archive" 2>/dev/null) || [ ! -r "$translated" ]; then
            printf 'copy:%s' "$stage"
            stage=
            exit 0
        fi
        cp "$translated" "$stage/bundle.tar.gz"
    fi
    (
        cd -P "$stage"
        printf '%s  bundle.tar.gz\n' "$digest" | sha256sum -c - >/dev/null
        tar -xzf bundle.tar.gz
        rm bundle.tar.gz
        printf '%s\n' "$digest" > .bundle-digest
    )
    check_files "$stage"
    mv -T "$stage" "$destination"
    stage=
fi
check_files "$destination"
owned_runtime "$destination" || {
    echo "The installed runtime does not match the bundle checksum."
    exit 1
}
