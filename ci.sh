#!/bin/sh
# Every check of the viewer.
set -e
cd "$(dirname "$0")"
cargo test -p rutty-view --locked
cargo build -p rutty-view --release --locked
