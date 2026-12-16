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
# Pin the physical directory before checking it. No target supplied from a user command is
# resolved again by the launcher after this point.
cd -P "$target"
[ "$(pwd -P)" = "$target" ] || refuse
command -v mountpoint >/dev/null
if ! mountpoint -q .; then
    [ "$6" = mount ] || refuse
    [ "$(stat -c '%u:%a' .)" = "$uid:700" ] || refuse
    [ -z "$(ls -A .)" ] || refuse
    mount -t drvfs "$source" . -o "metadata,uid=$uid,gid=$gid,umask=077"
    cd -P "$target"
fi
[ "$(pwd -P)" = "$target" ] && mountpoint -q . || refuse
[ -f "./$marker" ] && [ ! -L "./$marker" ] || refuse
case "$(stat -c '%u:%g:%a' "./$marker")" in
    "$uid:$gid:600"|"$uid:$gid:700") ;;
    *) refuse ;;
esac
