# SPDX-License-Identifier: Apache-2.0

default:
    cargo build --release

test:
    cargo test

run *args:
    cargo run --release -- {{args}}

install:
    ./install.sh
