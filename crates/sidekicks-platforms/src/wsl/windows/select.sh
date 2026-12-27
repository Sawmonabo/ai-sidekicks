trap 'printf "\nwithdrawn"' EXIT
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
command=$destination/bin/sidekicks
stage=
selected=
original=
is_selected() {
    [ -L "$1" ] && [ "$(stat -c '%d:%i' "$1")" = "$selected" ] &&
        [ "$(readlink "$1")" = "$command" ]
}
is_original() {
    [ -L "$1" ] && [ "$(stat -c '%d:%i' "$1")" = "$original" ] &&
        [ "$(readlink "$1")" = "$target" ]
}
finish_stage() {
    if [ -L "$stage/previous" ]; then
        is_original "$stage/previous" && rm "$stage/previous" || exit 1
    fi
    rmdir "$stage" || exit 1
}
cleanup() {
    [ -n "$stage" ] || return 0
    if [ -n "$selected" ] && is_selected "$link"; then
        # Claim only our candidate. A concurrent change wins the public name.
        mv -Tn "$link" "$stage/sidekicks" || exit 1
        if ! is_selected "$stage/sidekicks"; then
            mv -Tn "$stage/sidekicks" "$link" || exit 1
            exit 1
        fi
    fi
    if [ -L "$stage/sidekicks" ]; then
        if [ -L "$stage/previous" ] || [ -e "$stage/previous" ]; then
            mv -Tn "$stage/previous" "$link" || exit 1
        fi
        is_selected "$stage/sidekicks" && rm "$stage/sidekicks" || exit 1
    fi
    finish_stage
    printf "\nwithdrawn"
}
if [ "$target" != "$command" ]; then
    stage=$(mktemp -d "$home/.local/bin/.sidekicks.XXXXXXXX")
    trap cleanup EXIT
    trap 'exit 1' HUP INT TERM PIPE
    ln -s "$command" "$stage/sidekicks"
    selected=$(stat -c '%d:%i' "$stage/sidekicks")
    if [ -n "$target" ]; then
        original=$(stat -c '%d:%i' "$link")
        is_original "$link" || exit 1
        mv -Tn "$link" "$stage/previous"
        is_original "$stage/previous" || exit 1
    fi
    mv -Tn "$stage/sidekicks" "$link"
else
    selected=$(stat -c '%d:%i' "$link")
fi
# Keep the previous command and runtime until the host accepts the live
# channel and records its release. EOF before that point withdraws this link.
{
    is_selected "$link" || exit 1
    printf selected
    if IFS= read -r decision && [ "$decision" = commit ]; then
        trap - EXIT
        if [ -n "$stage" ]; then finish_stage; fi
        is_selected "$link" || exit 1
        if [ "$#" = 3 ]; then prune_runtimes "$destination" "$previous"; fi
        printf done
    fi
    exit 0
}
