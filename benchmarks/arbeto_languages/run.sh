#!/bin/sh
# The optional counting allocator belongs only to the temporary driver.
set -eu
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-"$root/target/arbeto-editor"}
cat > "$work/Cargo.toml" <<EOF
[workspace]
[package]
name = "arbeto-editor"
edition = "2024"
version = "0.0.0"
publish = false
[[bin]]
name = "editor"
path = "$root/benchmarks/arbeto_languages/editor.rs"
[dependencies]
arbeto = { path = "$root/crates/arbeto", features = ["format"] }
arbeto_codegen_example = { path = "$root/examples/arbeto_codegen" }
stats_alloc = { version = "0.1.10", optional = true }
EOF
rustc -V
cargo run -q --release --manifest-path "$work/Cargo.toml" --features stats_alloc
cargo run -q --release --manifest-path "$work/Cargo.toml" --locked
