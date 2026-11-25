# Maintainer: koi
_pkgname=dwm-rs
pkgname=$_pkgname-git
pkgver=r0.0000000
pkgrel=1
pkgdesc="Safe, pure-Rust dynamic window manager with dwmstatus panel integration"
arch=('x86_64' 'aarch64')
url="https://codeberg.org/kafudz/dwm"
license=('MIT')
depends=('glibc' 'gcc-libs')
makedepends=('cargo' 'rust' 'git')
optdepends=(
  'dwmstatus: status panel that shares the bar with this WM'
  'st: default terminal bound to Mod+Return'
)
provides=("$_pkgname")
conflicts=("$_pkgname")
# Cargo's release profile already strips the binary. Letting makepkg strip it
# again produces a different file than the build we validate locally.
options=('!strip' '!debug')

# Override to build from a local clone (committed state only), e.g.:
#   _repo=file:///home/koi/Codeberg/dwm makepkg -sri
_repo=${_repo:-https://codeberg.org/kafudz/dwm.git}
source=("$pkgname::git+$_repo#branch=main")
sha256sums=('SKIP')

pkgver() {
  cd "$pkgname"
  printf "r%s.%s" "$(git rev-list --count HEAD)" "$(git rev-parse --short HEAD)"
}

build() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  # makepkg injects --remap-path-prefix through RUSTFLAGS when its `debug`
  # option is on. That changes the binary even though Cargo already strips it.
  unset RUSTFLAGS DEBUG_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
  # Default features are the validated upstream-equivalent set. --all-features
  # only adds aliases and produces a different binary than local validation.
  cargo build --locked --release
}

check() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  unset RUSTFLAGS DEBUG_RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
  cargo test --locked --release
}

package() {
  cd "$pkgname"
  install -Dm755 "target/release/$_pkgname" "$pkgdir/usr/bin/$_pkgname"
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}
