#!/bin/sh
# The license texts of everything the compiler puts into the bridge: the crates and Rust's own library. Writes them to the output.
# Runs in the Dockerfile, in the folder with Cargo.toml, after the build. Stops if a crate comes without a text.
set -eu
part() { printf '\n======== %s\n' "$1"; }
echo "The program oldonos contains these libraries. Its own license is in LICENSE."
cargo tree --locked -e normal,no-proc-macro --prefix none --format '{p}|{l}' | sed 's/ (\*)$//' | sort -u | grep -v '^oldonos ' >/tmp/crates
[ -s /tmp/crates ]
while IFS='|' read -r crate license; do
    folder=$(ls -d "${CARGO_HOME:-$HOME/.cargo}"/registry/src/*/"$(echo "$crate" | sed 's/ v/-/')")
    part "$crate, $license"
    found=
    for file in "$folder"/LICENSE* "$folder"/COPYRIGHT* "$folder"/COPYING* "$folder"/NOTICE* "$folder"/UNLICENSE*; do
        [ -f "$file" ] || continue
        found=yes
        printf -- '-------- %s\n' "$(basename "$file")"
        cat "$file"
    done
    [ -n "$found" ] || { echo "no license text: $crate" >&2; exit 1; }
done </tmp/crates
docs=$(rustc --print sysroot)/share/doc/rust
part "$(rustc --version), standard library"
for file in COPYRIGHT LICENSE-MIT LICENSE-APACHE; do
    printf -- '-------- %s\n' "$file"
    cat "$docs/$file"
done
