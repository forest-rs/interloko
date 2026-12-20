#!/bin/sh
# run.sh provides the verified fixture, source directory and temporary manifest.
set -eu
mode=$1
root=$2
work=$3
db=$4
cat > "$work/Cargo.toml" <<EOF
[workspace]
[package]
name = "profile-arbeto"
edition = "2024"
version = "0.0.0"
publish = false
[[bin]]
name = "profile-arbeto"
path = "$root/benchmarks/arbeto_moo/profile.rs"
[dependencies]
arbeto = { path = "$root/crates/arbeto" }
dhat = { version = "0.3.3", optional = true }
[profile.release]
debug = 1
split-debuginfo = "packed"
EOF
bin="$CARGO_TARGET_DIR/release/profile-arbeto"
case "$mode" in
    sample)
        cargo build --release --manifest-path "$work/Cargo.toml"
        "$bin" "$db" &
        pid=$!
        sample "$pid" 5 1 -file "$CARGO_TARGET_DIR/sample.txt"
        wait "$pid"
        ;;
    dhat)
        cargo build --release --manifest-path "$work/Cargo.toml" --features dhat
        "$bin" "$db" "$CARGO_TARGET_DIR/dhat-heap.json"
        ;;
    *) echo "usage: run.sh [sample|dhat]" >&2; exit 2 ;;
esac
