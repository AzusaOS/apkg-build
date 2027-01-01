#!/usr/bin/env bash
# Build and re-import real packages on two indexed runtimes per language.
# Pass --offline after the first run to require cached packages and sources.
set -euo pipefail

bin=${APKG_BUILD:-target/release/apkg-build}
src=${APKG_RECIPES:?Set APKG_RECIPES to an Azusa recipes checkout}
dir=$(mktemp -d)
trap 'rm -rf "$dir"' EXIT
export NIXVM_HOST_PKG=0 APKG_RECIPES="$dir/recipes"
mkdir -p "$APKG_RECIPES"/{dev-python/six,dev-perl/Algorithm-Diff}
cp -R "$src/common" "$APKG_RECIPES/"

cd "$APKG_RECIPES/dev-perl/Algorithm-Diff"
cat > build.toml <<'PERL'
[versions]
list = ["1.1903"]
[[build]]
version = "*"
source = ["https://cpan.metacpan.org/authors/id/T/TY/TYEMQ/${P}.tar.gz"]
engine = "perl"
outputs = ["mod", "doc"]
runtimes = ["5.34.0", "5.40.0"]
archive_load = true
post_load = '''
cd /tmp
for v in 5.34.0 5.40.0; do
    tree=/pkg/main/$PKG.mod.$PVR.perl$v.$OS.$ARCH
    test -s "/pkg/main/$PKG.doc.$PVR.perl$v.$OS.$ARCH/man/man3/Algorithm::Diff.3pm"
    "/pkg/main/dev-lang.perl.core.$v.$OS.$ARCH/bin/perl" -I"$tree/lib/site" -MAlgorithm::Diff -e '
        die unless $INC{"Algorithm/Diff.pm"} eq "$ARGV[0]/lib/site/Algorithm/Diff.pm";
        print "$^V loaded $INC{q(Algorithm/Diff.pm)}\n"' "$tree"
done
'''
PERL
cat > metadata.toml <<'META'
[files."Algorithm-Diff-1.1903.tar.gz"]
size = 34174
hashes.sha256 = "30e84ac4b31d40b66293f7b1221331c5a50561a39d580d85004d9c1fff991751"
META
cd - >/dev/null

cd "$APKG_RECIPES/dev-python/six"
cat > build.toml <<'PYTHON'
[versions]
list = ["1.17.0"]
[[build]]
version = "*"
source = ["pypi"]
engine = "python"
outputs = ["mod"]
runtimes = ["3.11.8", "3.12.8"]
archive_load = true
post_load = '''
cd /tmp
for v in 3.11.8 3.12.8; do
    export PYTHONHOME=/pkg/main/dev-lang.python.core.$v.$OS.$ARCH
    tree=/pkg/main/$PKG.mod.$PVR.py$v.$OS.$ARCH/lib/python${v%.*}/site-packages
    stdlib=/pkg/main/dev-lang.python-modules.core.$v.$OS.$ARCH/lib/python${v%.*}
    PYTHONPATH="$tree:$stdlib" "$PYTHONHOME/bin/python3" -B -S -c '
import six, sys
assert six.__file__ == sys.argv[1] + "/six.py", six.__file__
assert six.__version__ == "1.17.0"
print(sys.version, "loaded", six.__file__)' "$tree"
done
'''
PYTHON
cat > metadata.toml <<'META'
[files."six-1.17.0.tar.gz"]
size = 34031
hashes.sha256 = "ff70335d468e7eb6ec65b95b99d3a2836546063f63acc5171de367e834932a81"
META
cd - >/dev/null

for pkg in dev-perl/Algorithm-Diff dev-python/six; do
    "$bin" build --arch amd64 --strict --source-date-epoch 1767225600 \
        --out-dir "$dir/out" --disk-size 4 -j4 "$@" "$pkg"
done
packages=("$dir/out"/*.squashfs)
test "${#packages[@]}" -eq 6
if [[ -n ${APKG_TEST_INVENTORY:-} ]]; then
    "$bin" archive --verify --list --json "$dir/out" > "$APKG_TEST_INVENTORY"
else
    "$bin" archive --verify "$dir/out"
fi
