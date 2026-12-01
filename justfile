# List all recipes
default:
    @just --list

# Run all tests
[group: 'test']
test:
	cargo test --all

# Run the unit tests and every suite outside the pty group. The unit tests
# run in one process with `cargo test`, which is several times quicker than
# one process per test, while nextest runs the other suites beside them; the
# two split the CPUs so neither starves the other's timing-sensitive tests.
[group: 'test']
test-fast:
	#!/usr/bin/env bash
	set -uo pipefail
	cpus=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)
	unit_threads=$(( cpus / 2 > 1 ? cpus / 2 : 1 ))
	rest_threads=$(( cpus - unit_threads > 1 ? cpus - unit_threads : 1 ))
	cargo test --bin coyote --quiet -- --test-threads "$unit_threads" &
	unit=$!
	cargo nextest run --all --test-threads "$rest_threads" \
		-E 'not group(pty) & not binary_id(coyote-ai::bin/coyote)'
	rest=$?
	wait "$unit"
	unit=$?
	exit $(( unit != 0 || rest != 0 ))

# Run only the pty suites whose binary name contains `area` (e.g. modals, tui_tools)
[group: 'test']
test-pty area:
	cargo nextest run --all -E 'group(pty) & binary(~{{ area }})'

# See what linter errors and warnings are unaddressed
[group: 'style']
lint:
	cargo clippy --all

# Run Rustfmt against all source files
[group: 'style']
fmt:
	cargo fmt --all

# Build the project for the current system architecture
# (Gets stored at ./target/[debug|release]/coyote)
[group: 'build']
[arg('build_type', pattern="debug|release")]
build build_type='debug':
	@cargo build {{ if build_type == "release" { "--release" } else { "" } }}

# Build a multi-platform Docker image (linux/amd64 + linux/arm64).
# Requires an active buildx builder with multi-platform support and a registry login.
# version: must match an existing GitHub release tag (e.g. 0.7.4)
# image:   registry/image name to push to (default: darkalex17/coyote)
[group: 'build']
docker-build version image='darkalex17/coyote':
	docker buildx build \
		--platform linux/amd64,linux/arm64 \
		--build-arg COYOTE_VERSION={{ version }} \
		--tag {{ image }}:{{ version }} \
		--tag {{ image }}:latest \
		.
