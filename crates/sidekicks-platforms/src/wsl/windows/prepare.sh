set -eu
exec 2>&1
PATH=/usr/bin:/bin
export PATH
umask 077
uid=$(id -u)
gid=$(id -g)
private() {
    [ ! -L "$1" ] || { echo "A WSL storage folder is a symbolic link: $1"; exit 1; }
    [ -d "$1" ] || mkdir "$1"
    [ "$(stat -c '%u:%a' "$1")" = "$uid:700" ] || {
        echo "The WSL storage folder must belong to the user and have mode 700: $1"
        exit 1
    }
}
home=$HOME
if [ -n "$1" ]; then
    home=$1
    private "$home"
fi
[ -d "$home" ] && [ "$(cd -P "$home" && pwd -P)" = "$home" ] || {
    echo "The WSL home must be a physical directory."
    exit 1
}
data=$home/$2
private "$data"
private "$data/runtime"
command -v mountpoint >/dev/null
mounted=yes
if ! mountpoint -q "$data/$3"; then
    mounted=no
    private "$data/$3"
fi
library=glibc
# A glibc distribution can also have the musl development tools installed.
if ! getconf GNU_LIBC_VERSION >/dev/null 2>&1; then
    for loader in /lib/ld-musl-*.so.1; do
        if [ -e "$loader" ]; then library=musl; fi
    done
fi
printf '%s\0%s\0%s\0%s\0%s\0' "$home" "$uid" "$gid" "$library" "$mounted"
