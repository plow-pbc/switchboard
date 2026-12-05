#!/bin/sh
# Installs the latest switchboard release to ~/.local/bin:
#   curl -fsSL https://github.com/plow-pbc/switchboard/releases/latest/download/install.sh | sh
# SWITCHBOARD_RELEASES overrides where releases are fetched from.
set -eu

releases=${SWITCHBOARD_RELEASES:-https://github.com/plow-pbc/switchboard/releases}
dest=$HOME/.local/bin

os=$(uname -s)
arch=$(uname -m)
case "$os-$arch" in
	Darwin-arm64) asset=switchboard-darwin-arm64 ;;
	Darwin-x86_64) asset=switchboard-darwin-x86_64 ;;
	Linux-x86_64) asset=switchboard-linux-x86_64 ;;
	Linux-aarch64 | Linux-arm64) asset=switchboard-linux-aarch64 ;;
	*)
		echo "switchboard: no release binary for $os $arch" >&2
		exit 1
		;;
esac

# The latest release's page is where releases/latest redirects to.
page=$(curl -fsSL -o /dev/null -w '%{url_effective}' "$releases/latest")
tag=${page##*/}
if ! printf '%s\n' "$tag" | grep -Eq '^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9]+)?$'; then
	echo "switchboard: could not find the latest release's tag at $releases/latest" >&2
	exit 1
fi

release=$releases/download/$tag
sum=$(curl -fsSL "$release/SHA256SUMS" | awk -v asset="$asset" '$2 == asset { print $1 }')
if [ -z "$sum" ]; then
	echo "switchboard: $release/SHA256SUMS lists no $asset" >&2
	exit 1
fi

mkdir -p "$dest"
tmp=$(mktemp "$dest/.switchboard.XXXXXX")
trap 'rm -f "$tmp"' EXIT
curl -fsSL "$release/$asset" -o "$tmp"
case $os in
	Darwin) got=$(shasum -a 256 "$tmp") ;;
	*) got=$(sha256sum "$tmp") ;;
esac
if [ "${got%% *}" != "$sum" ]; then
	echo "switchboard: $release/$asset doesn't match its hash in SHA256SUMS" >&2
	exit 1
fi
chmod 755 "$tmp"
mv -f "$tmp" "$dest/switchboard"
trap - EXIT
echo "switchboard $tag installed to $dest/switchboard"
case ":$PATH:" in
	*":$dest:"*) ;;
	*) echo "switchboard: add $dest to your PATH" ;;
esac
