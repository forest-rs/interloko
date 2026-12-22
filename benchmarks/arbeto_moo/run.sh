#!/bin/sh
# Keep the comparison's dependencies and local mooR checkout outside the workspace.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
db=${LAMBDACORE_DB:?Set LAMBDACORE_DB to LambdaCore-17May04.db}
echo "e453a0d4f837db9969e2fa00250c3a58aafcf0d843d96495c1dd81924ebf4747  $db" | shasum -a 256 -c -
rustc -V
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$root/target/moo-compare"}
case "${1:-}" in
    edits|reads|subtrees|reduce|layouts) driver=$1 ;;
    "") driver=main ;;
    *)
        sh "$root/benchmarks/arbeto_moo/profile.sh" "$1" "$root" "$work" "$db"
        exit
        ;;
esac
cat > "$work/Cargo.toml" <<EOF
[workspace]
[package]
name = "moo-compare"
edition = "2024"
version = "0.0.0"
publish = false
[[bin]]
name = "compare"
path = "$root/benchmarks/arbeto_moo/$driver.rs"
[dependencies]
arbeto = { path = "$root/crates/arbeto" }
stats_alloc = { version = "0.1.10", optional = true }
EOF
if [ "$driver" = main ]; then
    moor=$(cd "${MOOR:-$root/../../custodian/moor}" && pwd)
    git -C "$moor" rev-parse HEAD
    cat >> "$work/Cargo.toml" <<EOF
moor-compiler = { path = "$moor/crates/compiler" }
rowan = "0.16"
EOF
fi
if [ "$driver" = reduce ] || [ "$driver" = main ]; then
    cat >> "$work/Cargo.toml" <<EOF
[features]
default = ["arbeto/generated"]
[build-dependencies]
arbeto = { path = "$root/crates/arbeto", features = ["codegen"] }
EOF
    cat > "$work/build.rs" <<EOF
#[allow(dead_code)]
#[path = "$root/benchmarks/arbeto_moo/fixture.rs"]
mod fixture;

fn main() {
    let path = std::path::PathBuf::from(std::env::var_os("OUT_DIR").unwrap());
    let source = arbeto::codegen::parser(&fixture::grammar(), "verb").unwrap();
    std::fs::write(path.join("verb.rs"), source).unwrap();
}
EOF
fi
if [ "$driver" = layouts ]; then
    printf '%s\n' '[features]' 'default = ["arbeto/format"]' >> "$work/Cargo.toml"
fi
cargo run -q --release --manifest-path "$work/Cargo.toml" --features stats_alloc -- "$db"
cargo run -q --release --manifest-path "$work/Cargo.toml" --locked -- "$db"
