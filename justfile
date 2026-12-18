import 'tools.just'

_default:
    @just --list --unsorted

[group('dev')]
fmt *args:
    cargo fmt {{args}}

[group('dev')]
lint:
    cargo clippy --release --locked --all-targets -- -D warnings

[group('dev')]
test:
    cargo test --locked

# Check dependency sources, bans, and licenses against deny.toml
[group('dev')]
deny: (_require "cargo-deny")
    cargo deny --locked check sources bans licenses

# Check dependencies against the RustSec advisory database
[group('dev')]
audit: (_require "cargo-deny")
    cargo deny --locked check advisories

# Run the unit tests of the Python scripts
[group('dev')]
test-scripts: _require-python
    python3 -B -m unittest discover -s scripts -p '*_test.py'

# Run all checks (before commit, push, merge, release)
[group('dev')]
@checks: (fmt "--check") test-scripts deny lint test

[group('dev')]
run:
    cargo run --locked --bin mujina-minerd

# Pass "baseline" for the full check with the hashrate band. Needs
# the board powered. Set MUJINA_POOL_URL/MUJINA_POOL_USER to mine to
# a pool, or leave them unset to mine to the daemon's dummy source.
#
# Quick mining check on an attached Bitaxe Gamma
[group('hw')]
test-bitaxe-gamma tier='smoke':
    cargo test --locked --test bitaxe_gamma -- --ignored --nocapture --test-threads=1 {{tier}}

# Update all dependencies to their newest allowed versions
[group('deps')]
update-deps: _require-cargo-cooldown
    cargo update

# The single-crate recipes that follow edit the crate's lock entry and let
# cargo re-resolve it. The direct way, `cargo update -p`, also rewrites
# unrelated entries to older versions (rust-lang/cargo#5529).

# Update one crate to its newest allowed version; nothing else moves
[group('deps')]
update-dep crate: _require-cargo-cooldown _require-python
    scripts/lock-edit drop {{crate}}
    cargo update --workspace

# Move one crate to an exact version, even inside the cooldown
[group('deps')]
force-dep crate version: _require-cargo-cooldown _require-python
    scripts/lock-edit set {{crate}} {{version}}
    CARGO_RESOLVER_INCOMPATIBLE_PUBLISH_AGE=allow cargo update --workspace

# Bring Cargo.lock in line with Cargo.toml after a manifest edit
[group('deps')]
resolve-deps: _require-cargo-cooldown
    cargo update --workspace

# The fetch resolves the lock, which fills cargo's index cache, where
# the check reads publish times. With the crates already fetched it
# does nothing and needs no network.
#
# Fail if Cargo.lock gained a crates.io version younger than the cooldown
[group('deps')]
check-dep-cooldown base='origin/main': _require-python
    cargo fetch --locked
    scripts/check-dep-cooldown {{base}}

[private]
_require tool:
    @command -v {{tool}} >/dev/null || { \
        echo "error: {{tool}} is not installed; run 'just setup-tools'" >&2; \
        exit 1; }

# Keep in sync with build.Containerfile and CONTRIBUTING.md.
[private]
_require-python:
    @ver=$(python3 --version 2>/dev/null) && \
        python3 -c 'import sys; sys.exit(0 if sys.version_info >= (3, 11) else 1)' 2>/dev/null || { \
        echo "error: scripts require Python 3.11 or later (found ${ver:-none})" >&2; \
        exit 1; }

# Older cargo ignores the cooldown in .cargo/config.toml (silently
# before 1.98, or with a warning in 1.98--1.99), so dependency recipes
# refuse to run on cargo older than 1.100.
[private]
_require-cargo-cooldown:
    @ver=$(cargo --version 2>/dev/null) && \
        printf '%s\n' "$ver" | awk 'NR==1 && split($2, v, ".") >= 2 && (v[1]+0 > 1 || (v[1]+0 == 1 && v[2]+0 >= 100)) { ok=1 } END { exit !ok }' || { \
        echo "error: ${ver:-cargo not found} does not enforce the dependency cooldown; update to cargo 1.100 or later" >&2; \
        exit 1; }

BUILD_IMAGE := "mujina-build"
# These files decide the build toolchain image's content. tools.just
# qualifies because the image runs setup-tools from it.
IMAGE_INPUTS := "build.Containerfile tools.just"
# Tag with a content hash of the image inputs so we can detect
# staleness without rebuilding. This matters in CI where podman
# save/load doesn't preserve layer cache---podman build would
# rebuild from scratch even with a loaded image. The content-hash
# tag lets `podman image exists` skip the build entirely.
BUILD_TAG := shell('sha256sum ' + IMAGE_INPUTS + ' | sha256sum | cut -c1-12')

# Build the build toolchain image (skips if unchanged)
[group('container')]
build-image:
    podman image exists {{BUILD_IMAGE}}:{{BUILD_TAG}} || \
        podman build -t {{BUILD_IMAGE}}:{{BUILD_TAG}} -f build.Containerfile .

# Remove stale build toolchain images
[group('container')]
build-image-clean:
    podman images --format '{{{{.Repository}}:{{{{.Tag}}' \
        | grep '^{{BUILD_IMAGE}}:' \
        | grep -v ':{{BUILD_TAG}}$' \
        | xargs -r podman rmi

# The git config marks the mounted workspace as trusted, since git
# refuses a repository owned by another user.
#
# Run a just recipe inside the build toolchain image
[group('container')]
in-container *args: build-image
    mkdir -p .cache/cargo-registry .cache/cargo-git
    podman run --rm \
        -v "$(pwd)":/workspace:Z \
        -v "$(pwd)/.cache/cargo-registry":/usr/local/cargo/registry \
        -v "$(pwd)/.cache/cargo-git":/usr/local/cargo/git \
        -w /workspace \
        -e GIT_CONFIG_COUNT=1 \
        -e GIT_CONFIG_KEY_0=safe.directory \
        -e GIT_CONFIG_VALUE_0=/workspace \
        {{BUILD_IMAGE}}:{{BUILD_TAG}} \
        just {{args}}

# Check every commit from base to HEAD individually inside the build
# toolchain container, or the working tree when there are no new
# commits. The default base prefers a remote named upstream over
# origin and uses that remote's default branch.
# The CI pipeline. This is what GitHub Actions runs.
[group('ci')]
ci base="auto":
    #!/usr/bin/env bash
    set -euo pipefail
    base="{{base}}"
    if [ "$base" = "auto" ]; then
        remote=$(git remote | grep -qx upstream && echo upstream || echo origin)
        base=$(git symbolic-ref -q --short "refs/remotes/$remote/HEAD" \
            || echo "$remote/main")
    fi
    commits=$(git rev-list --reverse "$base"..HEAD)
    if [ -z "$commits" ]; then
        exec just in-container checks
    fi
    if ! git diff --quiet || ! git diff --cached --quiet; then
        echo "error: working tree dirty; commit or stash first, or run" >&2
        echo "'just in-container checks' to check only the working tree" >&2
        exit 1
    fi
    orig=$(git rev-parse --abbrev-ref HEAD)
    [ "$orig" = "HEAD" ] && orig=$(git rev-parse HEAD)
    trap 'git checkout --quiet "$orig"' EXIT
    for sha in $commits; do
        echo "::group::$(git log --oneline --no-decorate -1 "$sha")"
        git checkout --quiet "$sha"
        just in-container checks
        echo "::endgroup::"
    done

[group('container')]
container-build tag=`git rev-parse --abbrev-ref HEAD`:
    podman build -t mujina-minerd:{{tag}} -f Containerfile .

[group('container')]
container-push tag=`git rev-parse --abbrev-ref HEAD`:
    podman tag mujina-minerd:{{tag}} ghcr.io/256foundation/mujina-minerd:{{tag}}
    podman push ghcr.io/256foundation/mujina-minerd:{{tag}}

# Configure git to use the project's .githooks directory
[group('setup')]
setup-hooks:
    git config core.hooksPath .githooks
    @echo "Git hooks configured to use .githooks/"
    @ls .githooks/ | sed 's/^/  - /'
