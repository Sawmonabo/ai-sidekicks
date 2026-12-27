#!/bin/sh
# Run at the repository root with rootless Podman and both Linux architectures available.
set -eu

digest=deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e
image=docker.io/library/alpine@sha256:$digest
recipe=tools/sandbox
sha256sum -c "$recipe/sources.sha256"
stage=$(mktemp -d "$recipe/.build.XXXXXXXX")
cleanup() {
    if [ -d "$stage/previous" ] && [ ! -e "$recipe/programs" ]; then
        mv "$stage/previous" "$recipe/programs" || return 1
    fi
    rm -rf -- "$stage"
}
trap cleanup EXIT
for platform in amd64 arm64; do
    case "$platform" in
        amd64) arch=x86_64 ;;
        arm64) arch=aarch64 ;;
    esac
    mkdir "$stage/$arch"
    cp vendor/socat/COPYING "$stage/$arch/socat.COPYING"
    cp vendor/bubblewrap/COPYING "$stage/$arch/bwrap.COPYING"
    cp vendor/musl/COPYRIGHT "$stage/$arch/musl.COPYRIGHT"
    cp vendor/libcap/License "$stage/$arch/libcap.License"
    cp "$recipe/libcap-copyright.txt" "$stage/$arch/libcap.Copyright"
    podman run --rm --platform "linux/$platform" \
        -v "$PWD/vendor:/vendor:ro" -v "$PWD/$recipe/compile.sh:/compile.sh:ro" \
        -v "$PWD/$recipe/prefix.c:/prefix.c:ro" \
        -v "$PWD/$stage/$arch:/out" "$image" sh /compile.sh "$arch"
done

# One checksum list for the uncompressed executables embedded in each Linux target.
(
    cd "$stage"
    sha256sum aarch64/bwrap aarch64/socat aarch64/prefix \
        x86_64/bwrap x86_64/socat x86_64/prefix > SHA256SUMS
    for program in */bwrap */socat; do
        gzip -n -9 -c "$program" > "$program.gz"
        gzip -dc "$program.gz" > "$program"
    done
    sha256sum -c SHA256SUMS
    rm -- */bwrap */socat
)
mkdir "$stage/programs"
mv "$stage"/aarch64 "$stage"/x86_64 "$stage"/SHA256SUMS "$stage/programs/"
if [ -d "$recipe/programs" ]; then
    mv "$recipe/programs" "$stage/previous"
fi
mv "$stage/programs" "$recipe/"
