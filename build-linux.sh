#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="$HOME/.cache/tautog-build"
root="$CARGO_TARGET_DIR/buster"
mkdir -p "$root" 交付
fetch() {
    local deb="$CARGO_TARGET_DIR/${1##*/}"
    if ! echo "$2  $deb" | sha256sum -c --status; then
        curl -fsSL --retry 3 "https://archive.debian.org/debian/pool/main/$1" -o "$deb"
        echo "$2  $deb" | sha256sum -c -
    fi
    dpkg-deb -x "$deb" "$root"
}
fetch g/glibc/libc6_2.28-10+deb10u1_amd64.deb 0ee0f0bfcd7b59ffda1dbc76ef58fa79512913204f2a336206467bfbf45bc69f
fetch g/glibc/libc6-dev_2.28-10+deb10u1_amd64.deb 76b8413920d91a9a4289f99839933d0d30095e0ec12b05bb4f1a7f27e5ef4a55
fetch g/gcc-8/libgcc1_8.3.0-6_amd64.deb b1bb7611f3372732889d502cb1d09fe572b5fbb5288a4a8b1ed0363fecc3555a
lib=lib/x86_64-linux-gnu
# Debian's absolute linker symlinks must resolve inside the extracted sysroot.
for link in "$root/usr/$lib/"*.so; do
    if [[ -L "$link" && $(readlink "$link") == /lib/* ]]; then
        ln -sfn "$root$(readlink "$link")" "$link"
    fi
done
cargo rustc --release --locked --bin bt-ssh -- -C link-arg=--sysroot="$root" -C link-arg=-B"$root/usr/$lib/" -L native="$root/usr/$lib" -L native="$root/$lib"
bin="$CARGO_TARGET_DIR/release/bt-ssh"
"$root/$lib/ld-2.28.so" --library-path "$root/$lib:$root/usr/$lib" --list "$bin"
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
if [[ ! $version =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    echo "无法读取桌面版本" >&2
    exit 1
fi
install -m755 "$bin" "交付/tautog-linux-amd64-$version"
find 交付 -maxdepth 1 -type f \( -name 'tautog-linux-amd64' -o -name 'tautog-linux-amd64-*' \) ! -name "tautog-linux-amd64-$version" -delete
