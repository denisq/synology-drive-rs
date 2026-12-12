#!/bin/sh
# Installs SDrive from the latest GitHub release.
#   macOS: ~/Applications/SDrive.app (menu-bar app + background agent) and the `sdrive` command
#   Linux: the `sdrive` command
# usage: curl -fsSL https://github.com/denisq/synology-drive-rs/releases/latest/download/install.sh | sh
#
# Downloading with curl (not a browser) means macOS does not quarantine the binaries, so the
# unsigned app opens without a Gatekeeper warning. Nothing is installed system-wide: only
# ~/Applications/SDrive.app and a link in ~/.local/bin.
set -eu

repo="denisq/synology-drive-rs"
case "$(uname -s)" in
  Darwin) asset="sdrive-macos" ;;
  Linux)
    [ "$(uname -m)" = "x86_64" ] || { echo "only x86_64 Linux builds are published; build from source (cargo install --path .)" >&2; exit 1; }
    asset="sdrive-linux-x86_64" ;;
  *) echo "unsupported system: $(uname -s)" >&2; exit 1 ;;
esac

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
url="https://github.com/$repo/releases/latest/download/$asset.tar.gz"
echo "downloading $url"
curl -fsSL "$url" -o "$tmp/$asset.tar.gz"
if curl -fsSL "$url.sha256" -o "$tmp/$asset.tar.gz.sha256" 2>/dev/null; then
  (cd "$tmp" && if command -v shasum >/dev/null; then shasum -a 256 -c "$asset.tar.gz.sha256"; else sha256sum -c "$asset.tar.gz.sha256"; fi) >/dev/null \
    || { echo "checksum mismatch" >&2; exit 1; }
fi
tar -xzf "$tmp/$asset.tar.gz" -C "$tmp"

bin="$HOME/.local/bin"
mkdir -p "$bin"
if [ "$(uname -s)" = "Darwin" ]; then
  "$tmp/$asset/sdrive" app install
  ln -sf "$HOME/Applications/SDrive.app/Contents/MacOS/sdrive" "$bin/sdrive"
  open "$HOME/Applications/SDrive.app"
  echo "SDrive is in ~/Applications and in the menu bar. Next: log in under NAS connections, then add a task with New Task."
else
  install -m 755 "$tmp/$asset/sdrive" "$bin/sdrive"
fi
"$bin/sdrive" --version
case ":$PATH:" in
  *":$bin:"*) ;;
  *) echo "add $bin to your PATH to use the sdrive command, e.g.: echo 'export PATH=\"\$HOME/.local/bin:\$PATH\"' >> ~/.zshrc" ;;
esac
