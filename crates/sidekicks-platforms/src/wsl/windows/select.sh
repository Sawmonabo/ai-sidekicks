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
# A Linux CLI elsewhere on PATH can exist before its first database. Give a separate
# guest its own command and keep an existing verified link across upgrades.
data=${runtime%/*}
alternate=$home/.local/bin/sidekicks-windows
if ! owns_command "$link" && {
    [ "${data%/*}" != "$home" ] || [ -L "$link" ] || [ -e "$link" ] || owns_command "$alternate"
}; then
    link=$alternate
fi
target=
if { [ -L "$link" ] || [ -e "$link" ]; } && ! owns_command "$link"; then
    echo "Another program owns $link"
    exit 1
fi
if [ "$target" != "$destination/bin/sidekicks" ]; then
    stage=$(mktemp -d "$home/.local/bin/.sidekicks.XXXXXXXX")
    trap 'rm -f "$stage/sidekicks"; rmdir "$stage"' EXIT
    ln -s "$destination/bin/sidekicks" "$stage/sidekicks"
    mv -Tf "$stage/sidekicks" "$link"
fi
# Opening the same release again leaves its predecessor available for rollback.
if [ "$#" = 3 ]; then prune_runtimes "$destination" "$previous"; fi
