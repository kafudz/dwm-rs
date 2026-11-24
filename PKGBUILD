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
  'dmenu: application launcher bound to Mod+P'
  'st: default terminal bound to Mod+Return'
)
provides=("$_pkgname")
conflicts=("$_pkgname")
options=('!debug')

# Override to build from a local clone (committed state only), e.g.:
#   _repo=file:///home/koi/dwm makepkg -sri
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
  cargo build --locked --release --all-features
}

check() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  cargo test --locked --release --all-features
}

package() {
  cd "$pkgname"
  install -Dm755 "target/release/$_pkgname" "$pkgdir/usr/bin/$_pkgname"
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
}
