set -eu
exec 2>&1
PATH=/usr/sbin:/usr/bin:/sbin:/bin
export PATH
unset CDPATH
source=$1
target=$2
uid=$3
gid=$4
marker=$5
refuse() {
    echo "The WSL private mount could not be verified at $target."
    exit 1
}
rollback() {
    # Stay on the mounted root. Never detach another mount that now covers it.
    [ "$(pwd -P)" = "$target" ] && mountpoint -q . || exit 1
    [ "$(stat -c '%d:%i' .)" = "$(stat -c '%d:%i' "$target")" ] || exit 1
    # The failed server may still hold a handle while its channel closes.
    umount -l . || exit 1
}
command -v mountpoint >/dev/null
cd -P "$target"
[ "$(pwd -P)" = "$target" ] || refuse
[ "$(stat -c '%u:%a' ..)" = "$uid:700" ] || refuse
[ -f ../.windows-owner ] && [ ! -L ../.windows-owner ] &&
    [ "$(cat ../.windows-owner)" = "$7" ] || refuse
if ! mountpoint -q .; then
    [ "$6" = mount ] || refuse
    [ "$(stat -c '%u:%a' .)" = "$uid:700" ] || refuse
    [ -z "$(ls -A .)" ] || refuse
    mount -t drvfs "$source" . -o "metadata,uid=$uid,gid=$gid,umask=077"
    cd -P "$target"
    trap rollback EXIT
    trap 'exit 1' HUP INT TERM PIPE
elif [ "$6" = mount ]; then
    refuse
fi
[ "$(pwd -P)" = "$target" ] && mountpoint -q . || refuse
[ -f "./$marker" ] && [ ! -L "./$marker" ] || refuse
case "$(stat -c '%u:%g:%a' "./$marker")" in
    "$uid:$gid:600"|"$uid:$gid:700") ;;
    *) refuse ;;
esac
if [ "$6" = unmount ]; then
    cd -P ..
    [ "$(pwd -P)" = "${target%/*}" ] || refuse
    root_key=$(stat -c '%d:%i' .)
    owner_key=$(stat -c '%d:%i:%Z' .windows-owner)
    [ "$root_key:$owner_key" = "${8%%,*}" ] || refuse
    umount "./${target##*/}"
elif [ "$6" = mount ]; then
    # This must be the final compound command read from stdin. The host keeps
    # the pipe open until the handshake, CLI selection and store write finish.
    printf '\000'
    if IFS= read -r decision && [ "$decision" = keep ]; then
        trap - EXIT
        printf kept
    fi
    exit 0
fi
