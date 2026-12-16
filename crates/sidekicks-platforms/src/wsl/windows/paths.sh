set -eu
exec 2>&1
PATH=/usr/bin:/bin
export PATH
umask 077
unset CDPATH
check_directory() {
    [ -d "$1" ] && [ ! -L "$1" ] && [ "$(cd -P "$1" && pwd -P)" = "$1" ] || {
        echo "The WSL runtime path must be a physical directory: $1"
        exit 1
    }
}
