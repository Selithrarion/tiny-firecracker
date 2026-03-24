.PHONY: all build run-dev build-jailed run-jailed clean

TARGET_DIR := ./target/x86_64-unknown-linux-musl/debug
JAILER_BIN := $(TARGET_DIR)/jailer
VMM_BIN := $(TARGET_DIR)/tiny-firecracker

# make run-jailed ARGS="--id vm1 --uid 1000 --gid 1000"
ARGS ?=

all: build

build:
	cargo build
run-dev:
	cargo run --bin tiny-firecracker

build-jailed:
	@echo "building statically linked binary for musl target..."
	@rustup target add x86_64-unknown-linux-musl > /dev/null 2>&1
	cargo build --target x86_64-unknown-linux-musl

run-jailed: build-jailed
	sudo $(JAILER_BIN) --exec-file $(VMM_BIN) $(ARGS)

clean:
	cargo clean