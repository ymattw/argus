CARGO ?= cargo

AMD64_TARGET := x86_64-unknown-linux-musl
ARM64_TARGET := aarch64-unknown-linux-musl

.PHONY: all check test fmt clippy build-amd64 build-arm64 build-linux clean

all: build-linux

check: fmt clippy test

fmt:
	$(CARGO) fmt --check

clippy:
	$(CARGO) clippy --all-targets -- -D warnings

test:
	$(CARGO) test

build-amd64:
	$(CARGO) zigbuild --release --target $(AMD64_TARGET)

build-arm64:
	$(CARGO) zigbuild --release --target $(ARM64_TARGET)

build-linux: build-amd64 build-arm64

clean:
	$(CARGO) clean
