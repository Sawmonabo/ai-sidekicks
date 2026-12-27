#!/bin/sh
# Inside the pinned Alpine image only. Keep paths, timestamps and package records reproducible.
set -eu
export LC_ALL=C TZ=UTC SOURCE_DATE_EPOCH=1767225600
test "$(apk --print-arch)" = "$1"
apk add --no-cache build-base linux-headers meson ninja pkgconf xz grep sed
apk info -v > /tmp/packages
sort /tmp/packages > /out/packages.txt
mkdir /build
cd /build
for source in /vendor/musl/musl-1.2.6.tar.gz /vendor/libcap/libcap-2.78.tar.xz \
    /vendor/socat/socat-1.8.1.3.tar.gz /vendor/bubblewrap/bubblewrap-0.13.1.tar.xz; do
    tar -xf "$source"
done

# Use the pinned libc archive and startup objects for all three links.
(
    cd musl-1.2.6
    ./configure --prefix=/usr --disable-shared
    make install-libs install-headers
)
make -C libcap-2.78/libcap prefix=/usr lib=lib GOLANG=no install-static-cap

export CFLAGS=-Os LDFLAGS=-static-pie
(
    cd socat-1.8.1.3
    ./configure --disable-openssl --disable-readline --disable-libwrap --disable-fips
    make socat
    strip -o /out/socat socat
)
meson setup build bubblewrap-0.13.1 --buildtype=minsize --wrap-mode=nodownload \
    -Dprefer_static=true -Dtests=false -Dman=disabled -Dselinux=disabled \
    -Dbash_completion=disabled -Dzsh_completion=disabled
meson compile -C build bwrap
strip -o /out/bwrap build/bwrap

cc -std=c17 -Os -Wall -Wextra -Werror -static-pie -o /out/prefix /prefix.c
strip /out/prefix

for program in /out/socat /out/bwrap /out/prefix; do
    readelf -hld "$program" > headers
    case "$1" in
        aarch64) grep -q 'Machine:.*AArch64' headers ;;
        x86_64) grep -q 'Machine:.*X86-64' headers ;;
    esac
    if grep -Eq 'INTERP|NEEDED' headers; then
        echo "$program needs an external loader or library" >&2
        exit 1
    fi
done
