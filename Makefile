help:
	echo "Usage: make [build|check|test|format]"

build:
	cargo build --bin luajit-ripper --features cli --release

check:
	cargo clippy --all-targets --all-features

test:
	cargo test --all-features

format:
	cargo fmt --all
	dprint fmt
