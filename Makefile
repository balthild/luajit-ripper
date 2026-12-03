help:
	echo "Usage: make [build|check|format]"

build:
	cargo build --bin luajit-ripper --features cli --release

check:
	cargo clippy --all-targets

format:
	cargo fmt --all
	dprint fmt
