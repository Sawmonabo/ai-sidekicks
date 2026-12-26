resolve_profile "$1" "$2" "$5" "$9" remove
if [ ! -e "$data" ] && [ ! -L "$data" ]; then
    [ "${10}" = select ] || exit 1
    printf absent
    exit 0
fi
check_directory "$home"
check_private "$data"
if [ ! -e "$data/.windows-owner" ] && [ ! -L "$data/.windows-owner" ]; then
    [ "${10}" = select ] || exit 1
    check_unowned "$8"
    printf absent
    exit 0
fi
check_owner "$4"
command -v mountpoint >/dev/null
mounted=no
if mountpoint -q "$data/$3"; then mounted=yes; fi
if [ "$6" = erase ] && [ -e "$data/$7" ]; then
    echo "A Linux background service also uses $data."
    exit 1
fi
# Keep the same profile, ownership marker and managed entries through the unmount.
cd -P "$data"
owner=$4
action=$6
backups=$8
mount=$3
request=${10}
shift 10
root_key=$(stat -c '%d:%i' .)
owner_key=$(stat -c '%d:%i:%Z' .windows-owner)
check_selection() {
    [ "$(pwd -P)" = "$data" ] && [ "$(stat -c '%d:%i' "$data")" = "$root_key" ] || exit 1
    [ "$(stat -c '%d:%i:%Z' .windows-owner)" = "$owner_key" ] || exit 1
    check_owner "$owner"
}
entry_key() {
    if [ ! -e "./$1" ] && [ ! -L "./$1" ]; then printf 0; return; fi
    [ -d "./$1" ] && [ ! -L "./$1" ] || exit 1
    stat -c '%d:%i:%Z' "./$1"
}
check_selection
runtime_key=$(entry_key runtime)
selected=$root_key:$owner_key,$runtime_key
if [ "$action" = erase ]; then
    backup_lock=$1
    workspaces=$2
    shift 2
    for entry do
        case "$entry" in
            ""|*/*|.|..|"$backups"|projects|worktrees|.windows-owner|runtime|"$mount") exit 1 ;;
        esac
        key=$(entry_key "$entry")
        selected=$selected,$key
    done
fi
if [ "$request" = select ]; then
    printf '%s\0' "$selected"
    describe_profile "$mounted"
    exit 0
fi
[ "$mounted" = no ] && [ "$selected" = "$request" ] || exit 1
check_no_mounts "$data"
check_selection
if [ "$action" = erase ]; then
    for entry do
        if [ -d "./$entry" ] && [ ! -L "./$entry" ]; then
            if [ "$entry" = "$workspaces" ]; then
                for workspace in "./$entry"/* "./$entry"/.[!.]* "./$entry"/..?*; do
                    [ -e "$workspace" ] || [ -L "$workspace" ] || continue
                    name=${workspace##*/}
                    if [ "${#name}" -ne 36 ] || ! printf '%s\n' "$name" |
                        grep -Eq '^[[:xdigit:]]{8}(-[[:xdigit:]]{4}){3}-[[:xdigit:]]{12}$'; then
                        echo "The workspace entry $name does not belong to a session."
                        exit 1
                    fi
                done
                found=$(find "./$entry" -name "$backup_lock" -print -quit)
            else
                found=$(find "./$entry" \( -name "$backup_lock" -o -name .git \) -print -quit)
            fi
            if [ -n "$found" ]; then
                echo "Move the backup or checkout out of $data/$entry before erasing service data."
                exit 1
            fi
        fi
    done
fi
runtime=$data/runtime
if [ -e "$runtime" ] || [ -L "$runtime" ]; then check_private "$runtime"; fi
for link in "$login/.local/bin/sidekicks" "$login/.local/bin/sidekicks-windows"; do
    if [ -L "$link" ]; then
        check_directory "$login/.local/bin"
        if owns_command "$link"; then
            check_selection
            rm "$link"
        fi
    fi
done
if [ -d "$runtime" ]; then
    check_selection
    [ "$(entry_key runtime)" = "$runtime_key" ] || exit 1
    prune_runtimes "" ""
    if [ -z "$(ls -A "$runtime")" ]; then rmdir "$runtime"; fi
fi
if [ "$action" = erase ]; then
    # A selected absence grants no authority over a later occupant. Enter each
    # selected directory before removing its contents so a rename cannot redirect us.
    remaining=${selected#*,}
    for entry do
        remaining=${remaining#*,}
        key=${remaining%%,*}
        check_selection
        [ "$(entry_key "$entry")" = "$key" ] || exit 1
        [ "$key" != 0 ] || continue
        (
            cd -P "./$entry"
            [ "$(pwd -P)" = "$data/$entry" ] || exit 1
            check_no_mounts "$data/$entry"
            [ "$(stat -c '%d:%i:%Z' .)" = "$key" ] || exit 1
            find . -xdev -mindepth 1 -delete
        )
        check_selection
        [ "$(stat -c '%d:%i' "./$entry")" = "${key%:*}" ] || exit 1
        rmdir "./$entry"
    done
    check_selection
    if [ -d "./$mount" ] && [ ! -L "./$mount" ] && [ -z "$(ls -A "./$mount")" ]; then
        rmdir "./$mount"
    fi
    # If other files remain, a retry must still be able to verify this installation.
    if only_preserved_folders "$backups"; then
        check_selection
        rm .windows-owner
    fi
    cd -P "$home"
    [ "$(stat -c '%d:%i' "$data")" = "$root_key" ] || exit 1
    if [ -z "$(ls -A "$data")" ]; then rmdir "$data"; fi
fi
