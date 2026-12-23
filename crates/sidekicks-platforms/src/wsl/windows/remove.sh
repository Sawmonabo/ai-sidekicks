resolve_profile "$1" "$2" "$5" "$9" remove
if [ ! -e "$data" ] && [ ! -L "$data" ]; then printf absent; exit 0; fi
check_directory "$home"
check_private "$data"
if [ ! -e "$data/.windows-owner" ] && [ ! -L "$data/.windows-owner" ]; then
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
if [ "$#" = 9 ]; then describe_profile "$mounted"; exit 0; fi
[ "$mounted" = no ] || exit 1
cd -P "$data"
[ "$(pwd -P)" = "$data" ] || exit 1
check_no_mounts "$data"
runtime=$data/runtime
if [ -e "$runtime" ] || [ -L "$runtime" ]; then check_private "$runtime"; fi
for link in "$login/.local/bin/sidekicks" "$login/.local/bin/sidekicks-windows"; do
    if [ -L "$link" ]; then
        check_directory "$login/.local/bin"
        if owns_command "$link"; then rm "$link"; fi
    fi
done
if [ -d "$runtime" ]; then
    prune_runtimes "" ""
    if [ -z "$(ls -A "$runtime")" ]; then rmdir "$runtime"; fi
fi
if [ "$6" = erase ]; then
    backups=$8
    mount=$3
    shift 10
    backup_lock=$1
    workspaces=$2
    shift 2
    for entry do
        case "$entry" in
            ""|*/*|.|..|"$backups"|projects|worktrees|.windows-owner|runtime|"$mount") exit 1 ;;
        esac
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
    for entry do
        rm -rf -- "./$entry"
    done
    if [ -d "./$mount" ] && [ ! -L "./$mount" ] && [ -z "$(ls -A "./$mount")" ]; then
        rmdir "./$mount"
    fi
    # If other files remain, a retry must still be able to verify this installation.
    if only_preserved_folders "$backups"; then rm .windows-owner; fi
    cd -P "$home"
    if [ -z "$(ls -A "$data")" ]; then rmdir "$data"; fi
fi
