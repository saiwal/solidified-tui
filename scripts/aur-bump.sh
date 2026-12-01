#!/bin/sh
# Point packaging/aur at a published GitHub release and refresh checksums + .SRCINFO.
# Usage: scripts/aur-bump.sh 0.2.0   (after the v0.2.0 release exists)
# Then copy PKGBUILD and .SRCINFO into your clone of ssh://aur@aur.archlinux.org/solidified-tui-bin.git
# and commit/push there.
set -eu
ver=${1:?version, e.g. 0.2.0}
cd "$(dirname "$0")/../packaging/aur"
sed -i "s/^pkgver=.*/pkgver=$ver/; s/^pkgrel=.*/pkgrel=1/" PKGBUILD
updpkgsums
makepkg --printsrcinfo > .SRCINFO
rm -f ./*.tar.xz
