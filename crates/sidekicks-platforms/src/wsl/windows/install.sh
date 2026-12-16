set -eu
exec 2>&1
PATH=/usr/bin:/bin
export PATH
umask 077
destination=$1
archive=$2
digest=$3
check_directory() {
    [ -d "$1" ] && [ ! -L "$1" ] && [ "$(cd -P "$1" && pwd -P)" = "$1" ] || {
        echo "The WSL runtime path must be a physical directory: $1"
        exit 1
    }
}
if [ ! -e "$destination" ] && [ ! -L "$destination" ]; then
    if [ "$#" -eq 4 ]; then
        stage=$4
        check_directory "$stage"
    else
        stage=$(mktemp -d "$destination.stage.XXXXXXXX")
        if ! translated=$(wslpath -u "$archive" 2>/dev/null) || [ ! -r "$translated" ]; then
            printf 'copy:%s' "$stage"
            exit 0
        fi
        cp "$translated" "$stage/bundle.tar.gz"
    fi
    (
        cd -P "$stage"
        printf '%s  bundle.tar.gz\n' "$digest" | sha256sum -c - >/dev/null
        tar -xzf bundle.tar.gz
        rm bundle.tar.gz
        test -x bin/sidekicks-daemon && test -x bin/sidekicks
        printf '%s\n' "$digest" > .bundle-digest
    )
    mv -T "$stage" "$destination"
fi
check_directory "$destination"
check_directory "$destination/bin"
[ ! -L "$destination/.bundle-digest" ] && [ "$(cat "$destination/.bundle-digest")" = "$digest" ]
for binary in sidekicks sidekicks-daemon; do
    [ -x "$destination/bin/$binary" ] && [ ! -L "$destination/bin/$binary" ] || exit 1
done
