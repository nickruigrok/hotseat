#!/bin/sh
# Installs Hotseat from a GitHub release: the `hotseat` binary and, on
# macOS, the libkrun it runs Seats with, checked against the release's
# SHA256SUMS.txt before anything is put in place.
#
#   curl -fsSL https://raw.githubusercontent.com/nickruigrok/hotseat/main/install.sh | sh
#
# HOTSEAT_VERSION           the release, such as v0.1.0 (default: latest)
# HOTSEAT_INSTALL_DIR       where `hotseat` goes (default: $HOME/.local/bin)
# HOTSEAT_DATA_DIR          where libkrun goes (default:
#                           ${XDG_DATA_HOME:-$HOME/.local/share}/hotseat)
# HOTSEAT_RELEASE_BASE_URL  download from here instead: a mirror over
#                           https://, or http:// on this machine
set -eu

RELEASES=https://github.com/nickruigrok/hotseat/releases

say() {
  printf 'hotseat: %s\n' "$*"
}

die() {
  printf 'hotseat: %s\n' "$*" >&2
  exit 1
}

os=$(uname -s)
machine=$(uname -m)
case $os in
  Darwin)
    case $machine in
      arm64 | aarch64) target=aarch64-apple-darwin ;;
      *) die "Hotseat runs on Macs with Apple silicon; this one is $machine" ;;
    esac
    ;;
  Linux)
    case $machine in
      x86_64 | amd64) target=x86_64-unknown-linux-gnu ;;
      aarch64 | arm64) target=aarch64-unknown-linux-gnu ;;
      *) die "Hotseat runs on x86_64 and aarch64 Linux; this machine is $machine" ;;
    esac
    ;;
  *) die "Hotseat runs on Linux and macOS, not $os; on Windows, install it in WSL 2" ;;
esac

version=${HOTSEAT_VERSION:-latest}
if [ -n "${HOTSEAT_RELEASE_BASE_URL:-}" ]; then
  base=$HOTSEAT_RELEASE_BASE_URL
  while :; do
    case $base in
      */) base=${base%/} ;;
      *) break ;;
    esac
  done
elif [ "$version" = latest ]; then
  base=$RELEASES/latest/download
else
  case $version in
    *[!A-Za-z0-9._-]*) die "HOTSEAT_VERSION must be a release tag such as v0.1.0" ;;
    v*) ;;
    *) version=v$version ;;
  esac
  base=$RELEASES/download/$version
fi

# HTTPS, or plain HTTP to this machine alone; nothing that could hide
# another host, a query or a fragment in the address.
case $base in
  *[[:space:]]* | *[[:cntrl:]]* | *[?#@\\]*)
    die "HOTSEAT_RELEASE_BASE_URL must have no spaces, '?', '#' or '@'"
    ;;
esac
case $base in
  https:///* | https://:*)
    die "HOTSEAT_RELEASE_BASE_URL must name a host"
    ;;
  https://?*) scheme=https ;;
  http://127.0.0.1 | http://127.0.0.1[:/]* | http://localhost | http://localhost[:/]* | \
    "http://[::1]" | "http://[::1]"[:/]*)
    scheme=http
    ;;
  *) die "HOTSEAT_RELEASE_BASE_URL must be https://, or http:// on 127.0.0.1, localhost or [::1]" ;;
esac

if command -v curl >/dev/null 2>&1; then
  downloader=curl
elif command -v wget >/dev/null 2>&1; then
  downloader=wget
else
  die "install curl or wget, then run this again"
fi
if command -v sha256sum >/dev/null 2>&1; then
  hasher="sha256sum"
elif command -v shasum >/dev/null 2>&1; then
  hasher="shasum -a 256"
else
  die "install sha256sum or shasum, then run this again"
fi
command -v tar >/dev/null 2>&1 || die "install tar, then run this again"

# fetch URL FILE
fetch() {
  if [ "$downloader" = curl ]; then
    if [ "$scheme" = https ]; then
      curl -fsSL --globoff --max-redirs 5 --proto '=https' --proto-redir '=https' --tlsv1.2 \
        -o "$2" -- "$1"
    else
      curl -fsS --globoff --max-redirs 0 --proto '=http' --noproxy '127.0.0.1,localhost,::1' \
        -o "$2" -- "$1"
    fi
  elif [ "$scheme" = https ]; then
    wget -q --https-only --max-redirect=5 --secure-protocol=TLSv1_2 -O "$2" -- "$1"
  else
    wget -q --max-redirect=0 --no-proxy -O "$2" -- "$1"
  fi
}

# place SOURCE DESTINATION: copies SOURCE, with its mode, beside
# DESTINATION, then moves it over in one step, so nothing ever runs or
# loads a half-written file.
staging_file=''
place() {
  [ ! -d "$2" ] || die "$2 is a directory; remove it or choose another destination"
  part=$(dirname "$2")/.$(basename "$2").$$
  staging_file=$part
  if cp -p "$1" "$part" && mv -f "$part" "$2"; then
    staging_file=''
    return 0
  fi
  rm -f "$part"
  staging_file=''
  die "couldn't install $2"
}

archive=hotseat-$target.tar.gz
tmp=$(mktemp -d 2>/dev/null || mktemp -d -t hotseat)
cleanup() {
  [ -n "$staging_file" ] && rm -f "$staging_file"
  rm -rf "$tmp"
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT
trap 'cleanup; exit 143' TERM

say "downloading $archive from $base"
fetch "$base/$archive" "$tmp/$archive" || die "couldn't download $base/$archive"
fetch "$base/SHA256SUMS.txt" "$tmp/SHA256SUMS.txt" ||
  die "couldn't download $base/SHA256SUMS.txt"
# One `<sha256>  <file>` (or `<sha256> *<file>`) per line, as sha256sum
# writes it, where only the file's own name counts: the archive's SHA-256
# is the one line naming it.
expected=''
matches=0
cr=$(printf '\r')
while IFS=$(printf ' \t') read -r f1 f2 f3 || [ -n "$f1$f2$f3" ]; do
  if [ -n "$f3" ]; then
    f3=${f3%"$cr"}
  elif [ -n "$f2" ]; then
    f2=${f2%"$cr"}
  else
    f1=${f1%"$cr"}
  fi
  [ -n "$f1$f2$f3" ] || continue
  case $f1 in
    *[!0-9A-Fa-f]*) die "SHA256SUMS.txt is malformed; nothing was installed" ;;
  esac
  [ ${#f1} -eq 64 ] && [ -n "$f2" ] && [ -z "$f3" ] ||
    die "SHA256SUMS.txt is malformed; nothing was installed"
  case $f2 in
    *"$cr"*) die "SHA256SUMS.txt is malformed; nothing was installed" ;;
  esac
  sum_file=${f2#\*}
  sum_file=${sum_file##*/}
  if [ "$sum_file" = "$archive" ]; then
    matches=$((matches + 1))
    expected=$f1
  fi
done <"$tmp/SHA256SUMS.txt"
[ "$matches" -eq 1 ] ||
  die "SHA256SUMS.txt has no single SHA-256 for $archive; nothing was installed"
expected=$(printf '%s' "$expected" | tr 'A-F' 'a-f')
actual=$($hasher <"$tmp/$archive" | sed 's/[[:space:]].*//' | tr 'A-F' 'a-f')
[ "$actual" = "$expected" ] ||
  die "$archive doesn't match the SHA-256 published with it; nothing was installed"

mkdir "$tmp/release"
# -o (--no-same-owner) keeps root installs owned by root, never the build UID.
tar -xzof "$tmp/$archive" -C "$tmp/release" || die "couldn't unpack $archive"
[ -f "$tmp/release/hotseat" ] || die "$archive has no hotseat binary"

install_dir=${HOTSEAT_INSTALL_DIR:-$HOME/.local/bin}
data_dir=${HOTSEAT_DATA_DIR:-${XDG_DATA_HOME:-$HOME/.local/share}/hotseat}

chmod 0755 "$tmp/release/hotseat"
mkdir -p "$install_dir"
place "$tmp/release/hotseat" "$install_dir/hotseat"
say "installed $install_dir/hotseat"

# macOS releases bundle libkrun and libkrunfw, signed as built.
if [ -d "$tmp/release/lib" ]; then
  mkdir -p "$data_dir/lib"
  for library in "$tmp/release/lib"/*; do
    [ -f "$library" ] || continue
    place "$library" "$data_dir/lib/$(basename "$library")"
  done
  say "installed libkrun in $data_dir/lib"
fi
if [ -f "$tmp/release/THIRD_PARTY_LICENSES.txt" ]; then
  mkdir -p "$data_dir"
  place "$tmp/release/THIRD_PARTY_LICENSES.txt" "$data_dir/THIRD_PARTY_LICENSES.txt"
fi

case ":$PATH:" in
  *":$install_dir:"*) ;;
  *)
    say "$install_dir is not on your PATH; add it in your shell's profile:"
    printf '  export PATH="%s:$PATH"\n' "$install_dir"
    ;;
esac
say "next: \`hotseat doctor\` checks this machine; \`hotseat up\` starts a Seat, downloading its image the first time"
