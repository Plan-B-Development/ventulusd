#!/bin/bash
# build-arch.sh <out>: the Arch packages of the checked-out commit, revisions 1
# and 2, built from packaging/PKGBUILD as an unprivileged user. ci.yml's `arch`
# job runs it as root in an archlinux container; the lifecycle legs install the
# result. Run from the repository root.
#
# release.yml's build-test builds the same PKGBUILD from the tag's archive, which
# does not exist for an ordinary commit, so here the commit's own archive sits
# where makepkg looks before it downloads. check() is skipped: ci.yml's `test`
# job runs that suite. Revision 2 repackages the same build and exists only to
# test the upgrade path.
set -euo pipefail

out=$(realpath -m "${1:?usage: build-arch.sh <out>}")
[ -f packaging/PKGBUILD ] || { echo "run from the repository root" >&2; exit 2; }
name=ventulusd
version=$(sed -n 's/^pkgver=//p' packaging/PKGBUILD)
build=/home/builder/build

id builder > /dev/null 2>&1 || useradd -m builder
install -d "$build" "$out"
cp packaging/PKGBUILD packaging/*.install "$build/"
git archive --format=tar.gz --prefix="$name-$version/" -o "$build/$name-$version.tar.gz" HEAD
chown -R builder:builder "$build"

# --nodeps: the job installs the build tools; runtime dependencies are checked
# when the lifecycle legs install the package.
runuser -u builder -- env -C "$build" makepkg --nodeps --skipchecksums --nocheck --noconfirm
sed -i 's/^pkgrel=1$/pkgrel=2/' "$build/PKGBUILD"
runuser -u builder -- env -C "$build" makepkg --nodeps --repackage --noconfirm

for rev in 1 2; do
    # By name, so a missing package fails here and a -debug- one is left behind.
    cp "$build/$name-$version-$rev-x86_64.pkg.tar.zst" "$out/"
done
ls -l "$out"
