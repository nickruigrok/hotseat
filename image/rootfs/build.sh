#!/usr/bin/env bash
# Builds a Seat's root file system: a stripped Debian 13 (trixie) with
# Chromium, its fonts and audio, an unprivileged `seat` user (UID 1000) who
# may use sudo, and hotseat-guest at /sbin/hotseat-guest.
#
#   sudo image/rootfs/build.sh --guest target/release/hotseat-guest \
#     [--arch arm64|amd64] [--format squashfs|dir|tar.zst|release] [--out dist] \
#     [--mirror URL]
#
# --format squashfs (the default) writes rootfs.squashfs and its .sha256;
# --format dir writes the tree as rootfs/, which libkrun boots as is;
# --format tar.zst writes that tree as rootfs.tar.zst and its .sha256, as
# `hotseat` downloads it for libkrun and gVisor; --format release writes
# both rootfs.squashfs and rootfs.tar.zst from the same tree.
# Runs as root on a Debian or Ubuntu host of the same architecture, with
# debootstrap, debian-archive-keyring, squashfs-tools for squashfs and
# zstd for tar.zst.
# SOURCE_DATE_EPOCH (the last commit's time by default) pins every
# timestamp in the image.
set -euo pipefail

SUITE=trixie
PACKAGES=(
  chromium
  foot
  dbus
  at-spi2-core
  xwayland
  pulseaudio
  pulseaudio-utils
  ca-certificates
  curl
  gnupg
  git
  unzip
  xz-utils
  zstd
  sudo
  e2fsprogs
  fonts-inter
  fonts-noto-core
  fonts-noto-mono
  fonts-noto-color-emoji
)
SEAT_UID=1000

die() {
  echo "build.sh: $*" >&2
  exit 1
}

arch=$(dpkg --print-architecture 2>/dev/null || true)
format=squashfs
out=dist
mirror=http://deb.debian.org/debian
guest=

while (($# > 0)); do
  case $1 in
    --arch) arch=${2:?}; shift 2 ;;
    --arch=*) arch=${1#*=}; shift ;;
    --format) format=${2:?}; shift 2 ;;
    --format=*) format=${1#*=}; shift ;;
    --out) out=${2:?}; shift 2 ;;
    --out=*) out=${1#*=}; shift ;;
    --mirror) mirror=${2:?}; shift 2 ;;
    --mirror=*) mirror=${1#*=}; shift ;;
    --guest) guest=${2:?}; shift 2 ;;
    --guest=*) guest=${1#*=}; shift ;;
    -h | --help) sed -n '2,19p' "$0"; exit 0 ;;
    *) die "unknown argument $1" ;;
  esac
done

case $arch in
  arm64 | amd64) ;;
  *) die "--arch must be arm64 or amd64, not '$arch'" ;;
esac
case $format in
  squashfs | dir | tar.zst | release) ;;
  *) die "--format must be squashfs, dir, tar.zst or release, not '$format'" ;;
esac
[[ -n $guest && -f $guest ]] || die "--guest must name the hotseat-guest binary"
# An empty --out would put the image, and its `rm -rf`, at the root.
[[ -n $out ]] || die "--out must not be empty"
((EUID == 0)) || die "run as root: debootstrap and chroot need it"
[[ $(dpkg --print-architecture) == "$arch" ]] ||
  die "build $arch on a $arch host; this one is $(dpkg --print-architecture)"
command -v debootstrap >/dev/null || die "install debootstrap"
if [[ $format == squashfs || $format == release ]]; then
  command -v mksquashfs >/dev/null || die "install squashfs-tools"
fi
if [[ $format == tar.zst || $format == release ]]; then
  command -v zstd >/dev/null || die "install zstd"
fi

: "${SOURCE_DATE_EPOCH:=$(git log -1 --format=%ct 2>/dev/null || date +%s)}"
export SOURCE_DATE_EPOCH

work=$(mktemp -d)
root=$work/rootfs
cleanup() {
  if mountpoint -q "$root/proc"; then
    umount "$root/proc" || true
  fi
  # Never delete through a /proc still mounted: leave the tree instead.
  if mountpoint -q "$root/proc"; then
    echo "build.sh: $root/proc is still mounted; leaving $work" >&2
    return
  fi
  rm -rf "$work"
}
trap cleanup EXIT

keyring=/usr/share/keyrings/debian-archive-keyring.gpg
[[ -f $keyring ]] || die "install debian-archive-keyring"
script=/usr/share/debootstrap/scripts/$SUITE
[[ -e $script ]] || script=/usr/share/debootstrap/scripts/sid

debootstrap --variant=minbase --arch="$arch" --keyring="$keyring" \
  "$SUITE" "$root" "$mirror" "$script"

# Nothing starts services while packages install.
printf '#!/bin/sh\nexit 101\n' >"$root/usr/sbin/policy-rc.d"
chmod 0755 "$root/usr/sbin/policy-rc.d"
mount -t proc proc "$root/proc"

in_root() {
  chroot "$root" env DEBIAN_FRONTEND=noninteractive LC_ALL=C "$@"
}
in_root apt-get update
in_root apt-get install --yes --no-install-recommends "${PACKAGES[@]}"
# The folders every home keeps: the Seat's home starts with them, the guest
# makes them in a home without them, and Files never lets them go.
install -d -m 0755 "$root/etc/skel/Desktop" "$root/etc/skel/Documents" \
  "$root/etc/skel/Downloads"
in_root useradd --uid "$SEAT_UID" --user-group --create-home \
  --home-dir /home/seat --shell /usr/sbin/nologin seat

install -m 0755 "$guest" "$root/sbin/hotseat-guest"
# Apps open files and web pages through the desktop: a file with its default
# app, an http or https address in the Seat's browser.
install -d -m 0755 "$root/usr/local/bin"
cat <<'EOF' >"$root/usr/local/bin/xdg-open"
#!/bin/sh
exec /sbin/hotseat-guest open "$@"
EOF
chmod 0755 "$root/usr/local/bin/xdg-open"

# `seat` may run anything as root with sudo, keeping the Seat's egress proxy:
# hotseat-guest's app container bounds what that root can reach, and keeps
# sudo from raising anything outside it. A tar.zst or dir image loses these
# owners and modes (readable_tree below); hotseat-guest restores them at boot.
cat <<'EOF' >"$work/sudoers-seat"
Defaults !fqdn
Defaults env_keep += "HTTP_PROXY HTTPS_PROXY ALL_PROXY NO_PROXY http_proxy https_proxy all_proxy no_proxy"
seat ALL=(ALL:ALL) NOPASSWD: ALL
EOF
install -m 0440 -o root -g root "$work/sudoers-seat" "$root/etc/sudoers.d/seat"
in_root visudo -cf /etc/sudoers.d/seat || die "/etc/sudoers.d/seat doesn't parse"

# Expose foot in the launcher as a single clean "Terminal" entry running bash
# (seat's passwd shell stays /usr/sbin/nologin) and hide foot-server/footclient.
install -d -m 0755 "$root/usr/local/share/applications"
cat <<'EOF' >"$root/usr/local/share/applications/foot.desktop"
[Desktop Entry]
Type=Application
Name=Terminal
Comment=Command line terminal
Exec=foot /bin/bash
Icon=foot
EOF
chmod 0644 "$root/usr/local/share/applications/foot.desktop"
cat <<'EOF' >"$root/usr/local/share/applications/hotseat-settings.desktop"
[Desktop Entry]
Type=Application
Name=Settings
Comment=Appearance, desktop and system settings
Exec=/sbin/hotseat-guest settings
Icon=hotseat-settings
EOF
chmod 0644 "$root/usr/local/share/applications/hotseat-settings.desktop"
cat <<'EOF' >"$root/usr/local/share/applications/hotseat-files.desktop"
[Desktop Entry]
Type=Application
Name=Files
Comment=Browse and manage files
Exec=/sbin/hotseat-guest files
Icon=hotseat-files
Categories=System;FileManager;
EOF
chmod 0644 "$root/usr/local/share/applications/hotseat-files.desktop"
cat <<'EOF' >"$root/usr/local/share/applications/hotseat-image.desktop"
[Desktop Entry]
Type=Application
Name=Image Viewer
Comment=View pictures
Exec=/sbin/hotseat-guest image %f
Icon=hotseat-image
Categories=Graphics;Viewer;
MimeType=image/png;image/jpeg;image/webp;image/gif;image/bmp;image/vnd.microsoft.icon;image/x-icon;image/x-tga;image/x-portable-anymap;image/x-portable-bitmap;image/x-portable-graymap;image/x-portable-pixmap;image/x-portable-arbitrarymap;image/qoi;image/vnd.radiance;image/vnd.ms-dds;image/x-farbfeld;image/svg+xml;
EOF
chmod 0644 "$root/usr/local/share/applications/hotseat-image.desktop"
# No text/html: web pages keep opening in the browser.
cat <<'EOF' >"$root/usr/local/share/applications/hotseat-editor.desktop"
[Desktop Entry]
Type=Application
Name=Text Editor
Comment=Edit text and code
Exec=/sbin/hotseat-guest edit %f
Icon=hotseat-editor
Categories=Utility;TextEditor;
MimeType=text/plain;text/markdown;text/csv;text/tab-separated-values;text/x-log;text/rust;text/x-python;text/javascript;text/x-typescript;text/css;text/x-csrc;text/x-chdr;text/x-c++src;text/x-c++hdr;text/x-go;text/x-java;application/json;application/yaml;application/toml;application/xml;application/x-shellscript;application/sql;
EOF
chmod 0644 "$root/usr/local/share/applications/hotseat-editor.desktop"
cat <<'EOF' >"$root/usr/local/share/applications/hotseat-monitor.desktop"
[Desktop Entry]
Type=Application
Name=Activity Monitor
Comment=View CPU, memory, disk and running apps
Exec=/sbin/hotseat-guest monitor
Icon=hotseat-monitor
Categories=System;Monitor;
EOF
chmod 0644 "$root/usr/local/share/applications/hotseat-monitor.desktop"
# Double-clicking an archive extracts it beside itself; out of the menu.
cat <<'EOF' >"$root/usr/local/share/applications/hotseat-archive.desktop"
[Desktop Entry]
Type=Application
Name=Archive Extractor
Comment=Extract archives
Exec=/sbin/hotseat-guest extract %f
NoDisplay=true
MimeType=application/zip;application/x-tar;application/gzip;application/x-compressed-tar;application/zstd;application/x-zstd-compressed-tar;application/x-xz;application/x-xz-compressed-tar;application/x-bzip2;application/x-bzip-compressed-tar;
EOF
chmod 0644 "$root/usr/local/share/applications/hotseat-archive.desktop"
# Double-clicking a Debian package shows it, to install; out of the menu.
cat <<'EOF' >"$root/usr/local/share/applications/hotseat-deb.desktop"
[Desktop Entry]
Type=Application
Name=Package Installer
Comment=Install Debian packages
Exec=/sbin/hotseat-guest install %f
NoDisplay=true
MimeType=application/vnd.debian.binary-package;
EOF
chmod 0644 "$root/usr/local/share/applications/hotseat-deb.desktop"
for hidden in foot-server footclient; do
  cat <<'EOF' >"$root/usr/local/share/applications/${hidden}.desktop"
[Desktop Entry]
Type=Application
NoDisplay=true
EOF
  chmod 0644 "$root/usr/local/share/applications/${hidden}.desktop"
done
# Copy and paste as on a Mac or a PC, Control+C still interrupting: a
# viewer pastes with Control+V, and on a Mac its Command (Super) is still
# held as it does.
install -d -m 0755 "$root/etc/xdg/foot"
cat <<'EOF' >"$root/etc/xdg/foot/foot.ini"
[main]
title=Terminal
font=Noto Sans Mono:size=11
pad=10x8 center
resize-by-cells=no

[key-bindings]
clipboard-copy=Control+Shift+c Super+c XF86Copy
clipboard-paste=Control+v Control+Shift+v Super+v Control+Super+v Control+Shift+Super+v XF86Paste
EOF
chmod 0644 "$root/etc/xdg/foot/foot.ini"
# Chromium's GTK3 backend loads its built-in dark stylesheet by theme name
# when our desktop portal switches `gtk-theme` to `Adwaita-dark`.
install -d -m 0755 "$root/usr/share/themes/Adwaita-dark/gtk-3.0"
cat <<'EOF' >"$root/usr/share/themes/Adwaita-dark/gtk-3.0/gtk.css"
@import url("resource:///org/gtk/libgtk/theme/Adwaita/gtk-dark.css");
EOF
chmod 0644 "$root/usr/share/themes/Adwaita-dark/gtk-3.0/gtk.css"

umount "$root/proc"
in_root apt-get clean
# Prune terminfo to the lowercase entries Seats actually use. Debian's
# ncurses-term ships paths that differ only by ASCII case (e.g. a/ vs A/,
# 2621a vs 2621A), which abort `unsquashfs` on macOS case-insensitive APFS.
# Run inside the chroot so `cp -L` resolves symlinks strictly inside `$root`.
in_root sh -eu -c '
  terms="ansi dumb foot foot-direct foot-extra foot-extra-direct linux screen screen-256color tmux tmux-256color vt100 vt102 vt220 xterm xterm-256color xterm-color"
  dirs="/usr/share/terminfo /usr/lib/terminfo"
  # Stage both trees before replacing either so cross-directory symlinks resolve.
  for dir in $dirs; do
    [ -d "$dir" ] && [ ! -L "$dir" ] || continue
    tmp="${dir}.pruned"
    rm -rf "$tmp"
    mkdir -p "$tmp"
    for term in $terms; do
      sub=${term%"${term#?}"}
      src="$dir/$sub/$term"
      if [ -f "$src" ]; then
        mkdir -p "$tmp/$sub"
        cp -L "$src" "$tmp/$sub/$term"
        chmod 0644 "$tmp/$sub/$term"
      fi
    done
    find "$tmp" -type d -exec chmod 0755 {} +
  done
  for dir in $dirs; do
    tmp="${dir}.pruned"
    [ -d "$tmp" ] || continue
    rm -rf "$dir"
    mv "$tmp" "$dir"
  done
'
[[ -f $root/usr/share/terminfo/f/foot || -f $root/usr/lib/terminfo/f/foot ]] ||
  die "foot terminfo missing after pruning"
rm -f "$root/usr/sbin/policy-rc.d"
rm -rf "$root"/var/lib/apt/lists/* "$root"/var/cache/apt/* \
  "$root"/var/cache/debconf/*-old "$root"/var/lib/dpkg/*-old \
  "$root"/var/log/* "$root"/tmp/* "$root"/var/tmp/* \
  "$root"/usr/share/doc/* "$root"/usr/share/man/* "$root"/usr/share/info/* \
  "$root"/usr/share/lintian "$root"/usr/share/locale/*
# PID 1 mounts devtmpfs on /dev; drop static device nodes so non-root copies work.
rm -rf "$root"/dev/*
# Every boot gets its own machine id.
: >"$root/etc/machine-id"
# No account has a password: nothing in /etc/shadow is worth reading.
for file in "$root/etc/shadow" "$root/etc/gshadow"; do
  if [[ -f $file ]]; then
    sed -i -E 's/^([^:]*):[^:]*:/\1:*:/' "$file"
  fi
done
rm -f "$root/etc/passwd-" "$root/etc/group-" "$root/etc/shadow-" "$root/etc/gshadow-"
# macOS defaults to case-insensitive APFS; fail the build if any two paths in
# the rootfs differ only by ASCII case so `unsquashfs` never aborts on macOS.
collisions=$(
  find "$root" -mindepth 1 -printf '%P\n' \
    | LC_ALL=C awk '{
        k = tolower($0)
        if (k in seen) print seen[k] " <-> " $0
        else seen[k] = $0
      }'
)
if [[ -n $collisions ]]; then
  printf 'build.sh: case-insensitive path collisions in rootfs:\n%s\n' "$collisions" >&2
  exit 1
fi
find "$root" -newermt "@$SOURCE_DATE_EPOCH" -print0 |
  xargs -0r touch --no-dereference --date="@$SOURCE_DATE_EPOCH"

# hotseat copies a tree for each Seat as the user running it, who must read
# every file: Debian's root-only ones (/root, /etc/shadow) would fail the
# copy. A squashfs image keeps the modes it was built with.
readable_tree() {
  chmod -R u+rwX,go+rX "$root"
}

build_squashfs() {
  # mksquashfs 4.6+ refuses -mkfs-time/-all-time when SOURCE_DATE_EPOCH is also set.
  env -u SOURCE_DATE_EPOCH mksquashfs "$root" "$out/rootfs.squashfs" -noappend -comp zstd \
    -no-xattrs -mkfs-time "$SOURCE_DATE_EPOCH" -all-time "$SOURCE_DATE_EPOCH"
  (cd "$out" && sha256sum rootfs.squashfs >rootfs.squashfs.sha256)
  echo "Built $out/rootfs.squashfs"
}

build_tar_zst() {
  # Sorted, root-owned and dated SOURCE_DATE_EPOCH, then zstd, which keeps
  # no name or time: the same tree always gives the same archive.
  tar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
    -C "$root" -cf - . | zstd -T0 -19 --quiet --force -o "$out/rootfs.tar.zst"
  (cd "$out" && sha256sum rootfs.tar.zst >rootfs.tar.zst.sha256)
  echo "Built $out/rootfs.tar.zst"
}

mkdir -p "$out"
case $format in
  squashfs) build_squashfs ;;
  tar.zst)
    readable_tree
    build_tar_zst
    ;;
  release)
    build_squashfs
    readable_tree
    build_tar_zst
    ;;
  dir)
    readable_tree
    # The user who ran sudo owns the tree, so it is theirs to copy and
    # delete; a copy keeps no other owner anyway.
    if [[ -n ${SUDO_UID:-} && -n ${SUDO_GID:-} ]]; then
      chown -hR "$SUDO_UID:$SUDO_GID" "$root"
    fi
    rm -rf "$out/rootfs"
    mv "$root" "$out/rootfs"
    echo "Built $out/rootfs"
    ;;
esac
