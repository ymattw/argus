CARGO ?= cargo
CARGO_FLAGS ?=
DIST_DIR := dist

AMD64_TARGET := x86_64-unknown-linux-musl
ARM64_TARGET := aarch64-unknown-linux-musl

.PHONY: all check test fmt clippy build-amd64 build-arm64 build-linux \
	dist-amd64 dist-arm64 dist clean

all: build-linux

check: fmt clippy test

fmt:
	$(CARGO) fmt --check

clippy:
	$(CARGO) clippy --all-targets $(CARGO_FLAGS) -- -D warnings

test:
	$(CARGO) test $(CARGO_FLAGS)

build-amd64:
	$(CARGO) zigbuild --release $(CARGO_FLAGS) --target $(AMD64_TARGET)

build-arm64:
	$(CARGO) zigbuild --release $(CARGO_FLAGS) --target $(ARM64_TARGET)

build-linux: build-amd64 build-arm64

define package
	@pkg="argus-$(2)"; \
	bin="target/$(1)/release/argus"; \
	stage="target/staging/$${pkg}"; \
	file "$${bin}"; \
	ls -lh "$${bin}"; \
	rm -rf "$${stage}"; \
	mkdir -p "$${stage}" "$(DIST_DIR)"; \
	install -m 0755 "$${bin}" "$${stage}/argus"; \
	install -m 0755 assets/install.sh "$${stage}/install.sh"; \
	install -m 0644 assets/argus.service "$${stage}/argus.service"; \
	COPYFILE_DISABLE=1 tar --format ustar -C target/staging \
		-czf "$(DIST_DIR)/$${pkg}.tar.gz" "$${pkg}"; \
	rm -rf "$${stage}"; \
	(cd "$(DIST_DIR)" && \
		(sha256sum "$${pkg}.tar.gz" 2>/dev/null \
			|| shasum -a 256 "$${pkg}.tar.gz") \
		> "$${pkg}.tar.gz.sha256"); \
	ls -lh "$(DIST_DIR)/$${pkg}.tar.gz"
endef

dist-amd64: build-amd64
	$(call package,$(AMD64_TARGET),linux-x86_64)

dist-arm64: build-arm64
	$(call package,$(ARM64_TARGET),linux-aarch64)

dist: dist-amd64 dist-arm64

clean:
	$(CARGO) clean
	rm -rf $(DIST_DIR)
