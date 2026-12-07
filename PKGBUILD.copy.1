# Maintainer: koi
_pkgname=dwm-rs
pkgname=$_pkgname-git
pkgver=0.2.0.r0.g0000000
pkgrel=1
pkgdesc="Safe, pure-Rust dynamic window manager with a built-in status bar"
arch=('x86_64' 'aarch64')
url="https://codeberg.org/kafudz/dwm"
license=('MIT')

# Pure Rust X11 protocol implementation (x11rb) means no libX11 runtime dependency.
depends=('glibc' 'gcc-libs')
makedepends=('cargo' 'git' 'rust')

# CRITICAL: Arch clean chroots have no fonts. fontdb will panic in tests without this.
checkdepends=('ttf-dejavu' 'fontconfig')

optdepends=(
  'st: default terminal bound to Mod+Return'
  'xorg-xinit: for starting the X server and WM via startx'
  'bluez-utils: Bluetooth status icon and popup (bluetoothctl)'
)
provides=("$_pkgname")
conflicts=("$_pkgname")

# Cargo's release profile handles stripping and LTO. We disable makepkg's
# stripping, LTO, and debug injection to prevent double-stripping artifacts
# and ensure the binary exactly matches local `cargo build --release` validation.
options=('!strip' '!lto' '!debug')

# Override to build from a local clone (committed state only), e.g.:
#   _repo=file:///home/koi/Codeberg/dwm makepkg -sri
_repo=${_repo:-$url.git}
source=("$pkgname::git+$_repo#branch=main")
sha256sums=('SKIP')

pkgver() {
  cd "$pkgname"
  # Gracefully handle repositories with or without git tags
  local _tag=$(git describe --tags --abbrev=0 2>/dev/null || echo "0.2.0")
  local _commits=$(git rev-list --count HEAD)
  local _hash=$(git rev-parse --short HEAD)
  printf "%s.r%s.g%s" "${_tag#v}" "$_commits" "$_hash"
}

prepare() {
  cd "$pkgname"
  # Fetch dependencies offline to ensure reproducible builds in clean chroots
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  
  # Isolate Cargo from makepkg's environment flags
  unset RUSTFLAGS DEBUG_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
  
  # --frozen ensures Cargo uses the exact Cargo.lock without network access
  cargo build --frozen --release
}

check() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  unset RUSTFLAGS DEBUG_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
  
  # Tests require system fonts (fontdb) to pass in a clean chroot
  cargo test --frozen --release
}

package() {
  cd "$pkgname"
  
  # Install the binary
  install -Dm755 "target/release/$_pkgname" "$pkgdir/usr/bin/$_pkgname"

  # Session wrapper: a display manager does not read ~/.xinitrc, so run it
  # when present to keep the same environment, daemons and restart loop.
  install -Dm755 contrib/dwm-rs-session "$pkgdir/usr/bin/dwm-rs-session"
  
  # Install documentation and license
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  
  # Install XSession desktop entry for Display Managers (SDDM, LightDM, GDM)
  install -Dm644 /dev/stdin "$pkgdir/usr/share/xsessions/$_pkgname.desktop" <<EOF
[Desktop Entry]
Name=dwm-rs
Comment=Safe, pure-Rust dynamic window manager
Exec=dwm-rs-session
Type=Application
DesktopNames=dwm-rs
EOF
}