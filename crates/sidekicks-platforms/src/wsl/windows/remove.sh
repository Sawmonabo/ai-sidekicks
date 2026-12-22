home=${1:-$HOME}
[ "$home" = "$5" ] || { echo "The WSL installation changed homes."; exit 1; }
data=$home/$2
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
if [ "$#" = 8 ]; then describe_profile; exit 0; fi
[ "$mounted" = no ] || exit 1
cd -P "$data"
[ "$(pwd -P)" = "$data" ] || exit 1
check_no_mounts "$data"
runtime=$data/runtime
if [ -e "$runtime" ] || [ -L "$runtime" ]; then check_private "$runtime"; fi
link=$home/.local/bin/sidekicks
if [ -L "$link" ]; then
    check_directory "$home/.local/bin"
    target=$(readlink "$link")
    folder=${target%/bin/sidekicks}
    if [ "$target" != "$folder" ] && [ ! -L "$folder" ] && owned_runtime "$folder"; then
        rm "$link"
    fi
fi
if [ -d "$runtime" ]; then
    prune_runtimes "" ""
    if [ -z "$(ls -A "$runtime")" ]; then rmdir "$runtime"; fi
fi
if [ "$6" = erase ]; then
    for entry in ./* ./.[!.]* ./..?*; do
        case "$entry" in
            ./"$8"|./projects|./worktrees|./.windows-owner) continue ;;
        esac
        rm -rf -- "$entry"
    done
    rm .windows-owner
    cd -P "$home"
    if [ -z "$(ls -A "$data")" ]; then rmdir "$data"; fi
fi
