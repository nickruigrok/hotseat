#!/usr/bin/env bash
# Builds the guest kernel Firecracker boots Seats with: Linux from
# kernel.org's tarball, checked against its pinned SHA-256, configured from
# nothing (`allnoconfig`) plus config.fragment.
#
#   image/kernel/build.sh [--arch x86_64|arm64] [--out dist] [--jobs N]
#
# Writes vmlinux and its .sha256 to --out: the uncompressed ELF image on
# x86_64, the uncompressed Image on arm64, as Firecracker boots each.
# Runs on Linux with make, a C toolchain for the target (set CROSS_COMPILE
# to build for another architecture), flex, bison, bc, curl, tar and xz.
# SOURCE_DATE_EPOCH (the last commit's time by default) pins the build's
# timestamp, user and host, so the same tree builds the same kernel.
set -euo pipefail

VERSION=6.12.121
SHA256=7b2d2012e6ec4014dd5c4762100e110bc48ee03852ca687afde8a21e85d62608
URL="https://cdn.kernel.org/pub/linux/kernel/v6.x/linux-$VERSION.tar.xz"
# What a Seat needs; the build fails if one is lost.
REQUIRED=(
  VIRTIO_MMIO
  VIRTIO_BLK
  VIRTIO_VSOCKETS
  VMGENID
  SWAP
  ZRAM
  ZRAM_BACKEND_ZSTD
  ZRAM_DEF_COMP_ZSTD
  VIRTIO_BALLOON
  PAGE_REPORTING
  COMPACTION
  PSI
  SQUASHFS
  SQUASHFS_ZSTD
  SQUASHFS_FILE_DIRECT
  SQUASHFS_COMPILE_DECOMP_MULTI_PERCPU
  EXT4_FS
  OVERLAY_FS
  TMPFS
  TMPFS_XATTR
  DEVTMPFS
  SECCOMP_FILTER
  PID_NS
  UNIX
  EPOLL
  SIGNALFD
  TIMERFD
  MEMFD_CREATE
)

die() {
  echo "build.sh: $*" >&2
  exit 1
}

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
arch=$(uname -m)
out=dist
jobs=$(nproc 2>/dev/null || echo 1)

while (($# > 0)); do
  case $1 in
    --arch) arch=${2:?}; shift 2 ;;
    --arch=*) arch=${1#*=}; shift ;;
    --out) out=${2:?}; shift 2 ;;
    --out=*) out=${1#*=}; shift ;;
    --jobs) jobs=${2:?}; shift 2 ;;
    --jobs=*) jobs=${1#*=}; shift ;;
    -h | --help) sed -n '2,13p' "$0"; exit 0 ;;
    *) die "unknown argument $1" ;;
  esac
done

case $arch in
  x86_64 | amd64) arch=x86_64; target=vmlinux; image=vmlinux ;;
  arm64 | aarch64) arch=arm64; target=Image; image=arch/arm64/boot/Image ;;
  *) die "--arch must be x86_64 or arm64, not '$arch'" ;;
esac
[[ -n $out ]] || die "--out must not be empty"
[[ $jobs =~ ^[1-9][0-9]*$ ]] || die "--jobs must be a positive number, not '$jobs'"
for tool in curl tar xz make flex bison bc sha256sum; do
  command -v "$tool" >/dev/null || die "install $tool"
done

: "${SOURCE_DATE_EPOCH:=$(git -C "$here" log -1 --format=%ct 2>/dev/null || date +%s)}"
export KBUILD_BUILD_TIMESTAMP="@$SOURCE_DATE_EPOCH"
export KBUILD_BUILD_USER=hotseat
export KBUILD_BUILD_HOST=hotseat
export KBUILD_BUILD_VERSION=1

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

tarball="$work/linux-$VERSION.tar.xz"
echo "build.sh: downloading Linux $VERSION" >&2
curl -fsSL --proto '=https' --tlsv1.2 -o "$tarball" "$URL"
echo "$SHA256  $tarball" | sha256sum --check --quiet - ||
  die "linux-$VERSION.tar.xz doesn't match its pinned SHA-256"
tar -xJf "$tarball" -C "$work"
src="$work/linux-$VERSION"

make -C "$src" ARCH="$arch" KCONFIG_ALLCONFIG="$here/config.fragment" allnoconfig
for option in "${REQUIRED[@]}"; do
  grep -qx "CONFIG_$option=y" "$src/.config" ||
    die "CONFIG_$option is not set in the $arch configuration; check config.fragment"
done
make -C "$src" ARCH="$arch" -j"$jobs" "$target"

mkdir -p "$out"
cp "$src/$image" "$out/vmlinux"
(cd "$out" && sha256sum vmlinux >vmlinux.sha256)
echo "build.sh: wrote $out/vmlinux (Linux $VERSION, $arch)" >&2
