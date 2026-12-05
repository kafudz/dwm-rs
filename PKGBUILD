# Maintainer: kafudz
pkgname=st-rust
pkgver=0.2.7
pkgrel=1
pkgdesc='Small, memory-safe terminal emulator in Rust, ported from suckless st'
arch=('x86_64' 'aarch64')
url='https://codeberg.org/kafudz/st-rs'
license=('MIT')
depends=('gcc-libs' 'glibc' 'libxkbcommon' 'wayland' 'libx11' 'libxcb' 'ttf-dejavu' 'ttf-jetbrains-mono-nerd')
makedepends=('cargo' 'git' 'ncurses')
optdepends=('noto-fonts-emoji: color emoji glyph coverage'
            'noto-fonts-cjk: full Pan-CJK fallback glyph coverage (about 299 MiB installed)'
            'adobe-source-han-sans-cn-fonts: Simplified Chinese fallback glyphs'
            'adobe-source-han-sans-jp-fonts: Japanese fallback glyphs'
            'adobe-source-han-sans-kr-fonts: Korean fallback glyphs'
            'adobe-source-han-sans-tw-fonts: Traditional Chinese (Taiwan) fallback glyphs'
            'adobe-source-han-sans-hk-fonts: Traditional Chinese (Hong Kong) fallback glyphs'
            'wqy-microhei: compact Chinese outline fallback')
source=("$pkgname::git+$url.git")
sha256sums=('SKIP')

prepare() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  cargo fetch --target "$(rustc -vV | sed -n 's/host: //p')"
}

build() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  cargo build --frozen --release
}

check() {
  cd "$pkgname"
  export RUSTUP_TOOLCHAIN=stable
  export CARGO_TARGET_DIR=target
  cargo test --frozen --release
}

package() {
  cd "$pkgname"
  install -Dm755 "target/release/$pkgname" "$pkgdir/usr/bin/$pkgname"

  # terminfo entries (st-rust, st-rust-256color)
  install -dm755 "$pkgdir/usr/share/terminfo"
  tic -sx -o "$pkgdir/usr/share/terminfo" st-rust.info

  install -Dm644 LICENSE "$pkgdir/usr/share/licenses/$pkgname/LICENSE"
  install -Dm644 README.md "$pkgdir/usr/share/doc/$pkgname/README.md"
  install -Dm644 PORTING_NOTES.md "$pkgdir/usr/share/doc/$pkgname/PORTING_NOTES.md"
}
