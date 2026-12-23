private() {
    [ -d "$1" ] || mkdir "$1"
    check_private "$1"
}
resolve_profile "$1" "$2" "$7" "$8" prepare
if [ -n "$1" ]; then
    private "$home"
elif [ "$home" != "$login" ]; then
    for directory in "${home%/*}" "$home"; do
        [ -d "$directory" ] || mkdir "$directory"
        check_directory "$directory"
    done
fi
private "$data"
if [ -e "$data/$5" ]; then
    echo "A Linux background service already uses $data."
    exit 1
fi
if [ ! -e "$data/.windows-owner" ] && [ ! -L "$data/.windows-owner" ]; then
    check_unowned "$6"
    (set -C; printf '%s\n' "$4" > "$data/.windows-owner")
fi
check_owner "$4"
private "$data/runtime"
command -v mountpoint >/dev/null
mounted=yes
if ! mountpoint -q "$data/$3"; then
    mounted=no
    private "$data/$3"
fi
describe_profile "$mounted"
