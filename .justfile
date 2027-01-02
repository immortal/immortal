set shell := ["bash", "-euo", "pipefail", "-c"]

import '.justfiles/release.just'

# A version bump dates CHANGELOG.md and refreshes the separate fuzz lockfile
# along with the manifest and the main lockfile.
export RELEASE_BUMP_FILES := "CHANGELOG.md\nfuzz/Cargo.lock"

tools_manifest := "tools/Cargo.toml"
tools_target := "tools/target"

default:
    @just --list

fmt:
    cargo fmt --all
    cargo fmt --manifest-path {{tools_manifest}} --all

fmt-check:
    cargo fmt --all -- --check
    cargo fmt --manifest-path {{tools_manifest}} --all -- --check

yaml-lint:
    yamllint .

clippy:
    cargo clippy --workspace --all-targets --all-features --locked
    CARGO_TARGET_DIR={{tools_target}} cargo clippy --manifest-path {{tools_manifest}} --workspace --all-targets --all-features --locked

check:
    cargo check --workspace --all-targets --all-features --locked
    CARGO_TARGET_DIR={{tools_target}} cargo check --manifest-path {{tools_manifest}} --workspace --all-targets --all-features --locked

test:
    cargo test --workspace --locked
    CARGO_TARGET_DIR={{tools_target}} cargo test --manifest-path {{tools_manifest}} --workspace --locked

tools-build:
    CARGO_TARGET_DIR={{tools_target}} cargo build --manifest-path {{tools_manifest}} --workspace --locked

tools-check:
    yamllint tools
    cargo fmt --manifest-path {{tools_manifest}} --all -- --check
    CARGO_TARGET_DIR={{tools_target}} cargo clippy --manifest-path {{tools_manifest}} --workspace --all-targets --all-features --locked
    CARGO_TARGET_DIR={{tools_target}} cargo check --manifest-path {{tools_manifest}} --workspace --all-targets --all-features --locked
    CARGO_TARGET_DIR={{tools_target}} cargo test --manifest-path {{tools_manifest}} --workspace --locked

soak iterations="10":
    scripts/soak "{{ iterations }}"

resource-soak duration report_directory:
    sh scripts/resource-soak "{{ duration }}" "{{ report_directory }}"

validation-campaign duration report_directory:
    sh scripts/validation-campaign "{{ duration }}" "{{ report_directory }}"

validation-evidence report:
    awk -f scripts/validate-evidence.awk "{{ report }}"

install-check:
    for script in examples/run-immortal.sh examples/run-immortalctl.sh scripts/rehearse-upgrade scripts/resource-soak scripts/soak scripts/summarize-lifecycle-benchmarks scripts/test-validation-evidence scripts/validation-campaign contrib/freebsd/immortaldir contrib/freebsd/immortal_halt; do sh -n "$script" || exit 1; done
    scripts/rehearse-upgrade
    awk -f scripts/summarize-lifecycle-benchmarks.awk /dev/null > /dev/null
    sh scripts/test-validation-evidence
    bash scripts/test-size-check.sh
    if sh scripts/validation-campaign 0 /tmp/immortal-invalid-campaign > /dev/null 2>&1; then echo "zero validation duration was accepted" >&2; exit 1; fi

# Check the release scripts against stand-ins for GitHub; publishes nothing
release-check:
    cargo metadata --locked --manifest-path fuzz/Cargo.toml --format-version 1 > /dev/null
    shellcheck --severity=warning .github/scripts/*.sh scripts/size-check.sh scripts/test-size-check.sh scripts/traceability-check.sh scripts/test-release-bump.sh scripts/test-release-develop.sh scripts/test-github-release.sh scripts/test-repository-rules.sh scripts/test-candidate-check.sh scripts/test-archive-checks.sh
    bash scripts/test-release-bump.sh
    bash scripts/test-release-develop.sh
    bash scripts/test-github-release.sh
    bash scripts/test-repository-rules.sh
    bash scripts/test-candidate-check.sh
    bash scripts/test-archive-checks.sh

# Refuse changes other than documents and evidence since the tested candidate
candidate-check:
    @bash .github/scripts/candidate-check.sh

# Compare the branch and tag rules on GitHub with .github/rulesets.json; read-only
rules-check:
    @bash .github/scripts/repository-rules.sh check

# Apply .github/rulesets.json on GitHub (maintainer only)
rules-apply:
    @bash .github/scripts/repository-rules.sh apply

# Publish the tested develop commit and fast-forward main (maintainer only)
release:
    @bash .github/scripts/release-develop.sh

_release-bump-metadata version:
    @bash .github/scripts/changelog.sh release {{quote(version)}}
    cargo update --quiet --manifest-path fuzz/Cargo.toml

audit:
    cargo audit

deny:
    cargo deny --all-features check

lint-policy:
    @if matches="$(git grep --untracked -nE '#!?\[(cfg_attr\(.*)?(allow|expect)\(' -- '*.rs' ':(exclude,glob)crates/*/tests/**' ':(exclude,glob)tools/*/tests/**')"; then \
        printf '%s\n' "$matches"; \
        echo "production lint exceptions are forbidden; refactor the code or keep a narrow exception in crates/*/tests" >&2; \
        exit 1; \
    elif (( $? > 1 )); then \
        echo "could not search for lint exceptions" >&2; \
        exit 1; \
    fi

# Refuse Rust files over their size limit, and growth of those listed as over it
size-check:
    scripts/size-check.sh

# Record files that became smaller; never raises or adds an entry
size-update:
    scripts/size-check.sh --update

# Require every test named in TRACEABILITY.md to exist
traceability-check:
    scripts/traceability-check.sh

ci: lint-policy size-check traceability-check yaml-lint fmt-check clippy check test audit deny install-check release-check

build:
    cargo build --workspace --release --locked

help-immortal:
    cargo run --quiet -p immortal -- --help

help-immortalctl:
    cargo run --quiet -p immortalctl -- --help

help-immortaldir:
    cargo run --quiet -p immortaldir -- --help
