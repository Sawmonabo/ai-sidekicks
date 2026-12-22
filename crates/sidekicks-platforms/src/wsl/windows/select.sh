home=$1
destination=$2
previous=${3:-}
runtime=$(dirname "$destination")
check_private "$destination"
check_directory "$destination/bin"
for directory in "$home/.local" "$home/.local/bin"; do
    [ -d "$directory" ] || mkdir "$directory"
    check_directory "$directory"
done
link=$home/.local/bin/sidekicks
if [ -L "$link" ]; then
    target=$(readlink "$link")
    folder=${target%/bin/sidekicks}
    [ "$target" != "$folder" ] && [ ! -L "$folder" ] && owned_runtime "$folder" || {
        echo "Another program owns $link"
        exit 1
    }
elif [ -e "$link" ]; then
    echo "Another program owns $link"
    exit 1
fi
if [ "${target:-}" != "$destination/bin/sidekicks" ]; then
    stage=$(mktemp -d "$home/.local/bin/.sidekicks.XXXXXXXX")
    trap 'rm -f "$stage/sidekicks"; rmdir "$stage"' EXIT
    ln -s "$destination/bin/sidekicks" "$stage/sidekicks"
    mv -Tf "$stage/sidekicks" "$link"
fi
# Opening the same release again leaves its predecessor available for rollback.
if [ "$#" = 3 ]; then prune_runtimes "$destination" "$previous"; fi
