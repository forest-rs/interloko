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
if [ "$#" -gt 0 ]; then
    sh "$root/benchmarks/arbeto_moo/profile.sh" "$1" "$root" "$work" "$db"
    exit
fi
moor=$(cd "${MOOR:-$root/../../custodian/moor}" && pwd)
git -C "$moor" rev-parse HEAD
cat > "$work/Cargo.toml" <<EOF
[workspace]
[package]
name = "moo-compare"
edition = "2024"
version = "0.0.0"
publish = false
[[bin]]
name = "compare"
path = "$root/benchmarks/arbeto_moo/main.rs"
[dependencies]
arbeto = { path = "$root/crates/arbeto" }
moor-compiler = { path = "$moor/crates/compiler" }
stats_alloc = { version = "0.1.10", optional = true }
rowan = "0.16"
EOF
cargo run -q --release --manifest-path "$work/Cargo.toml" --features stats_alloc -- "$db"
cargo run -q --release --manifest-path "$work/Cargo.toml" --locked -- "$db"
