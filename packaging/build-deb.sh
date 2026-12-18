#!/usr/bin/env bash
set -euo pipefail

output_dir="${1:-dist}"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

target="${TARGET:-$(rustc -vV | sed -n 's/^host: //p')}"

cargo build --locked --release --target "$target"

binary="target/$target/release/vmfs6"
test -x "$binary" || { echo "Missing built binary: $binary" >&2; exit 1; }

case "$target" in
  x86_64-*) deb_arch=amd64 ;;
  aarch64-*) deb_arch=arm64 ;;
  *) echo "Unsupported package target: $target" >&2; exit 1 ;;
esac

version="$(awk -F '"' '/^version *=/ { print $2; exit }' Cargo.toml)"
package_name="vmfs6"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
package_root="$tmp/package"
mkdir -p "$output_dir" "$package_root/DEBIAN" "$package_root/usr/bin"

install -m 0755 "$binary" "$package_root/usr/bin/vmfs6"

cat >"$package_root/DEBIAN/control" <<EOF
Package: $package_name
Version: $version
Section: utils
Priority: optional
Architecture: $deb_arch
Maintainer: ${DEBFULLNAME:-vmfs6 maintainers} <${DEBEMAIL:-vmfs6@example.invalid}>
Recommends: fuse3
Description: Read-only VMFS6 datastore reader
EOF

output="$output_dir/${package_name}_${version}_${deb_arch}.deb"
dpkg-deb --root-owner-group --build "$package_root" "$output"

echo "Built $output"
