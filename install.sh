#!/bin/sh
# Installs the latest yadbc release for the current user, no root needed:
#   curl -fsSL https://raw.githubusercontent.com/bretanac93/yadbc/master/install.sh | sh
# Linux: binaries in ~/.local/bin, plus a desktop entry and icon.
# NixOS: the flake, through nix profile.
# macOS: yadbc.app in ~/Applications, yadbc-mcp linked into ~/.local/bin.
# YADBC_VERSION=v0.1.0 picks a release; PREFIX changes ~/.local.
set -eu

repo=bretanac93/yadbc
version=${YADBC_VERSION:-latest}
prefix=${PREFIX:-$HOME/.local}

# NixOS has no /lib64 loader or system libraries where a prebuilt binary
# looks for them, so the release archive can't start there: install the
# flake instead, which Nix builds with the right library paths.
if [ -e /etc/NIXOS ]; then
  if [ "$version" = latest ]; then
    # The tag the latest release redirects to, not whatever is on master.
    version=$(curl -fsSLI -o /dev/null -w '%{url_effective}' "https://github.com/$repo/releases/latest")
    version=${version##*/}
  fi
  flake="github:$repo/$version"
  echo "yadbc: NixOS: installing $flake with nix profile (it builds from source, a few minutes)"
  exec nix --extra-experimental-features 'nix-command flakes' profile install "$flake"
fi

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) asset=yadbc-linux-x86_64.tar.gz ;;
  Linux-aarch64 | Linux-arm64) asset=yadbc-linux-aarch64.tar.gz ;;
  Darwin-*) asset=yadbc-macos-universal.zip ;;
  *) echo "yadbc: no release for $(uname -s) $(uname -m); build from source (see README)" >&2; exit 1 ;;
esac

if [ "$version" = latest ]; then
  base="https://github.com/$repo/releases/latest/download"
else
  base="https://github.com/$repo/releases/download/$version"
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
echo "Downloading $asset ($version)"
curl -fsSL -o "$tmp/$asset" "$base/$asset"
curl -fsSL -o "$tmp/SHA256SUMS" "$base/SHA256SUMS"
(
  cd "$tmp"
  line=$(grep " $asset\$" SHA256SUMS) || { echo "yadbc: $asset missing from SHA256SUMS" >&2; exit 1; }
  if command -v sha256sum >/dev/null; then echo "$line" | sha256sum -c - >/dev/null
  else echo "$line" | shasum -a 256 -c - >/dev/null; fi
) || { echo "yadbc: checksum mismatch, nothing installed" >&2; exit 1; }

mkdir -p "$prefix/bin"
case "$asset" in
  *.zip)
    mkdir -p "$HOME/Applications"
    (cd "$tmp" && unzip -q "$asset")
    rm -rf "$HOME/Applications/yadbc.app"
    mv "$tmp/yadbc.app" "$HOME/Applications/"
    # Not notarized yet: clear the download quarantine so Gatekeeper opens it.
    xattr -dr com.apple.quarantine "$HOME/Applications/yadbc.app" 2>/dev/null || true
    ln -sf "$HOME/Applications/yadbc.app/Contents/MacOS/yadbc-mcp" "$prefix/bin/yadbc-mcp"
    echo "Installed ~/Applications/yadbc.app and $prefix/bin/yadbc-mcp"
    ;;
  *)
    tar -xzf "$tmp/$asset" -C "$tmp"
    # Remove the old binaries rather than write over them: Linux refuses to
    # change a running program's file, and yadbc updates itself through this.
    rm -f "$prefix/bin/yadbc" "$prefix/bin/yadbc-mcp"
    cp -R "$tmp/yadbc/." "$prefix/"
    # Launchers often don't have ~/.local/bin on PATH: point at the binary.
    desktop="$prefix/share/applications/com.cesarbretana.yadbc.desktop"
    sed -i "s|^Exec=yadbc|Exec=$prefix/bin/yadbc|" "$desktop"
    command -v update-desktop-database >/dev/null && update-desktop-database -q "$prefix/share/applications" || true
    echo "Installed $prefix/bin/yadbc and $prefix/bin/yadbc-mcp, with a desktop entry"
    ;;
esac

case ":$PATH:" in
  *":$prefix/bin:"*) ;;
  *) echo "Add $prefix/bin to your PATH to run yadbc from a terminal." ;;
esac
