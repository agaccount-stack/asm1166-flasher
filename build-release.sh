#!/usr/bin/env bash
# Builds the static Linux binary and packs it into dist/. Runs on Linux, and on Windows in
# Git Bash. Two runs on the same computer give the same bytes.
set -euo pipefail
export LC_ALL=C

cd "$(dirname "${BASH_SOURCE[0]}")"
target=x86_64-unknown-linux-musl
version=$(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)
name="asm1166-flasher-$version-x86_64-linux"
file_time='2026-12-25 00:00:00 UTC'

# Paths as the compiler sees them: with backslashes on Windows.
native() {
    if command -v cygpath >/dev/null; then cygpath -w "$1"; else printf '%s\n' "$1"; fi
}
cargo_home=$(cd "${CARGO_HOME:-$HOME/.cargo}" && pwd)
sysroot=$(rustc --print sysroot)

# Keep the paths of this computer out of the binary.
export CARGO_ENCODED_RUSTFLAGS
CARGO_ENCODED_RUSTFLAGS=$(printf '%s\x1f%s\x1f%s' \
    "--remap-path-prefix=$(native "$cargo_home")=cargo" \
    "--remap-path-prefix=$(native "$PWD")=asm1166-flasher" \
    "--remap-path-prefix=$(native "$sysroot")=rust")
cargo build --release --locked --target "$target"

work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/$name"
binary="$work/$name/asm1166-flasher"
cp "${CARGO_TARGET_DIR:-target}/$target/release/asm1166-flasher" "$binary"

user=${USER:-${USERNAME:-$(id -un)}}
for private in "$HOME" "$(native "$HOME")" "$(native "$HOME" | tr '\\' '/')" \
    "/$user/" "\\$user\\" "$(native "$PWD")"; do
    if grep -aFq -- "$private" "$binary"; then
        echo "The binary contains a path of this computer: $private" >&2
        exit 1
    fi
done

# Licences of everything that is linked into the binary.
{
    echo "asm1166-flasher contains the following software of others."
    cargo tree --locked --target "$target" --edges normal,no-proc-macro --prefix none \
        --format '{p}|{l}' | sed 's/ (\*)$//' | sort -u | grep -v '^asm1166-flasher ' |
        while IFS='|' read -r package license; do
            read -r crate crate_version _ <<<"$package"
            folder=$(echo "$cargo_home"/registry/src/*/"$crate-${crate_version#v}")
            printf '\n\n==== %s %s (%s) ====\n' "$crate" "${crate_version#v}" "$license"
            # Where there is a choice, this program uses the MIT licence.
            texts=$(find "$folder" -maxdepth 1 -type f -iname 'LICENSE-MIT*')
            [ -n "$texts" ] || texts=$(find "$folder" -maxdepth 1 -type f -iname 'LICENSE*')
            [ -n "$texts" ] || { echo "No licence text for $crate" >&2; exit 1; }
            printf '%s\n' "$texts" | sort | while IFS= read -r text; do
                echo
                tr -d '\r' <"$text"
            done
        done
    cat <<'NOTICE'


==== Rust standard library ====

Copyright The Rust Project Developers (see https://thanks.rust-lang.org) and the authors of
the libraries in it: addr2line, adler2, cfg-if, gimli, hashbrown, libc, memchr, miniz_oxide,
object, rustc-demangle. Used under the Apache License 2.0, except memchr, which is in the
public domain (Unlicense). It also contains libunwind of the LLVM project, under the Apache
License 2.0 with the LLVM exception. Both texts follow.

NOTICE
    licenses="$sysroot/share/doc/rust/licenses"
    tr -d '\r' <"$licenses/Apache-2.0.txt"
    echo
    tr -d '\r' <"$licenses/LLVM-exception.txt"
    cat <<'NOTICE'


==== musl libc (MIT) ====

Copyright (c) 2005-2020 Rich Felker, et al.

Permission is hereby granted, free of charge, to any person obtaining
a copy of this software and associated documentation files (the
"Software"), to deal in the Software without restriction, including
without limitation the rights to use, copy, modify, merge, publish,
distribute, sublicense, and/or sell copies of the Software, and to
permit persons to whom the Software is furnished to do so, subject to
the following conditions:

The above copyright notice and this permission notice shall be
included in all copies or substantial portions of the Software.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
NOTICE
} >"$work/$name/THIRD-PARTY-LICENSES.txt"
cp README.md LICENSE "$work/$name/"
mkdir "$work/$name/docs"
cp docs/protocol.md docs/image-format.md "$work/$name/docs/"

# Two steps, because Windows does not store which files are programs.
pack() { tar -C "$work" --format=ustar --owner=0 --group=0 --numeric-owner --mtime="$file_time" "$@"; }
pack --mode=755 -cf "$work/$name.tar" "$name/asm1166-flasher"
pack --mode=644 -rf "$work/$name.tar" "$name/README.md" "$name/LICENSE" "$name/THIRD-PARTY-LICENSES.txt" \
    "$name/docs/protocol.md" "$name/docs/image-format.md"
mkdir -p dist
gzip -9n <"$work/$name.tar" >"dist/$name.tar.gz"
(cd dist && sha256sum "$name.tar.gz" >SHA256SUMS && cat SHA256SUMS)
