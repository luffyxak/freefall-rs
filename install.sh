#!/bin/sh
# Installs the Freefall brain (Rust) on an Apple silicon Mac. See the README
# for the one-line command. It downloads the latest release from GitHub,
# checks its SHA-256, and puts `freefall` in ~/.local/bin. Nothing else on
# your Mac is changed.
set -eu
REPO=luffyxak/freefall-rs
ASSET=freefall-macos-arm64.tar.gz
DEST=${FREEFALL_INSTALL_DIR:-$HOME/.local/bin}

if [ "$(uname -s)" != Darwin ] || [ "$(uname -m)" != arm64 ]; then
  echo "This installer is for Apple silicon Macs. Elsewhere, build from source: see the README." >&2
  exit 1
fi

TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
URL=https://github.com/$REPO/releases/latest/download
echo "Downloading the latest Freefall brain..."
curl -fsSL "$URL/$ASSET" -o "$TMP/$ASSET"
curl -fsSL "$URL/$ASSET.sha256" -o "$TMP/$ASSET.sha256"
want=$(cut -d' ' -f1 "$TMP/$ASSET.sha256")
got=$(shasum -a 256 "$TMP/$ASSET" | cut -d' ' -f1)
if [ "$want" != "$got" ]; then
  echo "The download is damaged (SHA-256 does not match). Nothing was installed." >&2
  exit 1
fi
tar -xzf "$TMP/$ASSET" -C "$TMP"
mkdir -p "$DEST"
mv "$TMP/freefall" "$DEST/freefall"
chmod +x "$DEST/freefall"
# curl adds no quarantine flag, but remove one if something else did.
xattr -d com.apple.quarantine "$DEST/freefall" 2>/dev/null || true
echo "Installed $DEST/freefall"

case ":$PATH:" in
  *":$DEST:"*) ;;
  *)
    echo
    echo "Add it to your PATH once (zsh):"
    echo "  echo 'export PATH=\"$DEST:\$PATH\"' >> ~/.zshrc && source ~/.zshrc"
    ;;
esac
echo
echo "Next: run  freefall  (it asks a few questions the first time, then starts)."
