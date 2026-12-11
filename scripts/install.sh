#!/bin/sh
set -eu
umask 077
export LC_ALL=C

fail() {
    printf 'QuotaRibbon: %s\n' "$1" >&2
    exit 1
}

[ "$(/usr/bin/uname -s)" = Darwin ] || fail 'prebuilt releases require macOS; run cargo build --locked --release to build from source'

root=$(/usr/bin/dirname "$0")
CDPATH='' cd -P -- "$root/.."

version=$(/usr/bin/awk '
    /^[[:space:]]*\[/ { exit }
    /^[[:space:]]*version[[:space:]]*=/ {
        if ($0 !~ /^[[:space:]]*version[[:space:]]*=[[:space:]]*"[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?(\+[0-9A-Za-z-]+(\.[0-9A-Za-z-]+)*)?"[[:space:]]*(#.*)?$/) exit 1
        split($0, fields, "\"")
        version = fields[2]
        count++
    }
    END {
        if (count != 1) exit 1
        print version
    }
' herdr-plugin.toml) || fail 'invalid version in herdr-plugin.toml'

asset=quotaribbon-macos-universal
base="https://github.com/fluzzy/herdr-quotaribbon/releases/download/v$version"

download() {
    attempt=1
    while ! /usr/bin/curl -q --proto '=https' --proto-redir '=https' --tlsv1.2 -fsSL \
        --connect-timeout 15 --max-time 120 --output "$tmp/$1" -- "$base/$1"
    do
        [ "$attempt" -lt 6 ] || return 1
        /bin/sleep 3
        attempt=$((attempt + 1))
    done
}

[ ! -L ./bin ] || fail 'bin directory is a symlink'
/bin/mkdir -p ./bin
dest=./bin/quotaribbon
[ ! -d "$dest" ] || fail 'bin/quotaribbon is a directory'
tmp=''
trap 'if [ -n "$tmp" ]; then /bin/rm -rf "$tmp"; fi' 0
trap 'exit 1' HUP INT TERM
tmp=$(/usr/bin/mktemp -d ./bin/.quotaribbon.XXXXXXXX)

download SHA256SUMS || fail "download failed for SHA256SUMS (release v$version is incomplete or unavailable)"
sha256=$(/usr/bin/awk -v "asset=$asset" '
    $2 == asset || $2 == "*" asset {
        if (NF != 2 || length($1) != 64 || $1 !~ /^[0-9a-fA-F]+$/) exit 1
        sha256 = tolower($1)
        count++
    }
    END {
        if (count != 1) exit 1
        print sha256
    }
' "$tmp/SHA256SUMS") || fail "release v$version is incomplete: SHA256SUMS has no valid, unique entry for $asset"
download "$asset" || fail "download failed for $asset (release v$version is incomplete or unavailable)"

payload="$tmp/$asset"
actual=$(/usr/bin/env -i PATH=/usr/bin:/bin /usr/bin/shasum -a 256 < "$payload") || fail 'SHA-256 calculation failed'
[ "${actual%% *}" = "$sha256" ] || fail 'SHA-256 mismatch'
case $(/usr/bin/hexdump -n 4 -e '4/1 "%02x"' "$payload") in
    cafebabe|cafebabf) ;;
    *) fail 'download is not a universal Mach-O' ;;
esac

/bin/chmod 0755 "$payload"
/bin/mv -fh "$payload" "$dest"
