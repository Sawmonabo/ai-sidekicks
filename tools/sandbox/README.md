# Linux sandbox programs

The Linux service carries two independent provider tools and a small [command entry](prefix.c). The entry starts the service's command wrapper with a clean environment. It is a separate executable because a dynamic loader could otherwise act on a local server's environment before the wrapper could check its permission. On first start they work offline in a native home or in a WSL distribution. A static musl build runs on both musl and glibc systems. Distribution packages depend on their own libraries, and the available third-party static builds predate upstream fixes. Building from source lets us pin the programs and their linked libraries together.

## Build inputs

The unmodified archives and license texts are under [vendor](../../vendor/). The build checks every entry in [sources.sha256](sources.sha256) before unpacking anything.

| Source | Verification | License |
| --- | --- | --- |
| [socat 1.8.1.3](http://www.dest-unreach.org/socat/download/socat-1.8.1.3.tar.gz) | [Fedora source checksums](https://src.fedoraproject.org/rpms/socat/blob/rawhide/f/sources) for the HTTP download | GPL-2.0-only, OpenSSL disabled |
| [bubblewrap 0.13.1](https://github.com/containers/bubblewrap/releases/tag/v0.13.1) | Upstream release archive | LGPL-2.0-or-later, distributed with the LGPL 2.1 text |
| [musl 1.2.6](https://distfiles.alpinelinux.org/distfiles/v3.25/musl-1.2.6.tar.gz) | [Alpine's source checksum](https://github.com/alpinelinux/aports/blob/3.25-stable/main/musl/APKBUILD) | MIT and accompanying notices |
| [libcap 2.78](https://www.kernel.org/pub/linux/libs/security/linux-privs/libcap2/libcap-2.78.tar.xz) | [Kernel.org checksums](https://www.kernel.org/pub/linux/libs/security/linux-privs/libcap2/sha256sums.asc) | BSD-3-Clause with [copyright notices](libcap-copyright.txt) |

Keep these four archives, notices and both scripts available with the corresponding distributed version. All three programs travel with their license texts. The command entry links only musl. Its small executable stays uncompressed for copying directly into a protected command channel. The service runs the programs as separate processes.

## Prepare a Linux build

Run `sh tools/sandbox/build.sh` at the repository root before compiling the Linux service if the packaged files are missing or an input has changed. It needs a Linux machine with rootless Podman, support for Linux amd64 and arm64 containers, gzip and sha256sum. Only the build needs network access for the [Alpine 3.25 image](https://github.com/docker-library/repo-info/blob/master/repos/alpine/remote/3.25.md) and its compiler packages.

The script pins the multi-architecture image by digest. It builds at a fixed path and date, checks the executables' architectures and static linkage, then verifies the gzip round trip. The image digest covers the base system. Each target records the installed compiler and tool versions in `packages.txt` because Alpine updates its package index independently.

For an update, replace the archives and notices, confirm the upstream digests, and update the source list, compilation paths and versions in [the Linux package table](../../crates/sidekicks-platforms/src/linux/sandbox_programs.rs). Build twice with matching package versions. Compare all three executables and `programs/SHA256SUMS` before committing the complete `programs/` folder. The service reads that same list to verify each uncompressed executable at installation.
