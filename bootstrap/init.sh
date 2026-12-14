# Sourced by the native recipe runner inside each new guest.
set -eo pipefail
core=/pkg/main/$PKG.core.$PVRF
dev=/pkg/main/$PKG.dev.$PVRF
libs=/pkg/main/$PKG.libs.$PVRF
glibc=/pkg/main/sys-libs.glibc.dev.linux.$ARCH
libdir=lib$LIBSUFFIX
zdev=/pkg/main/sys-libs.zlib.dev
zlibs=/pkg/main/sys-libs.zlib.libs
gmp=/pkg/main/dev-libs.gmp.core
mpfr=/pkg/main/dev-libs.mpfr.core
mpc=/pkg/main/dev-libs.mpc.core

build_install() {
    make -j"$NPROC" "$@"
    make -j"$NPROC" "$@" DESTDIR="$D" install
}

gnu() {
    cd "$T"
    "$S/configure" --prefix="$core" --build="$CHOST" --disable-nls "$@"
    build_install
}
