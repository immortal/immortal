# Release-candidate procedure

Immortal binaries and `immortal-core` are one versioned product. A release
candidate is eligible only when every item below has direct evidence; a green
workflow definition or an unreviewed local measurement is not sufficient.

## External gates

- Linux, macOS, and FreeBSD each have at least ten retained lifecycle benchmark
  runs across three days at one commit, with reviewed per-platform ceilings.
- Installation and shutdown have been exercised on real Linux and FreeBSD
  target hosts using the examples in [INSTALL.md](INSTALL.md). The macOS
  LaunchDaemon drill is intentionally not required: macOS is not a server
  target, and the gate makes no macOS production-readiness claim.
- The exact candidate has completed the 24-hour Linux, macOS, and FreeBSD fault
  campaigns plus the seven-day FreeBSD canary defined in
  [VALIDATION.md](VALIDATION.md), with reviewed cleanup and trend evidence.

These gates cannot be checked by elapsed time, intention, or generated text.

### The candidate and the release commit

`validation/CANDIDATE` records the full SHA of the commit the evidence was
collected on. Recording results and dating the changelog create later commits, so
the release commit may differ from the candidate, but only in Markdown documents
and in files under `validation/`. A `metadata.txt` under `validation/evidence/`
must also name the candidate's full SHA. `just candidate-check` verifies both on a
clean checkout, and the release workflow refuses to publish without it. It cannot
tell whether the evidence is complete: check the gates below.

Any other change, including one to dependencies, the compiler version, service
files, scripts, or workflows, needs a new candidate and new evidence.

### Gate status

[VALIDATION.md](VALIDATION.md#current-candidate-evidence) owns the evidence;
this summary only says what it covers.

| Gate | Last evidence | Release commit |
|---|---|---|
| Lifecycle benchmarks and ceilings | Met at `208a99f` on Linux, with ceilings accepted for its current host, and macOS | Open: FreeBSD |
| Install, boot, shutdown, upgrade, and rollback drills | Passed at `208a99f` on Linux and FreeBSD, including the ordered shutdown | Met at the candidate |
| 24-hour campaigns | Met at `208a99f` on Linux and macOS | Open: FreeBSD record |
| Seven-day FreeBSD canary | Met at `912d90e` | Open |
| Process library | Met with `fork` 0.12.1 at `ee8aa20` | Recheck in CI |

Linked dependencies, configuration parsing, and the directory watcher changed
after `912d90e`, so its evidence does not carry over by itself. Repeat each open
gate at the commit in `validation/CANDIDATE`, or record in VALIDATION.md why the
earlier evidence still describes it.

The process library is the published crates.io `fork` 0.12.1 release, built from
fork commit `2105bd6679b450f3ec6a4026d60f5e867bd8352e` and locked in
`Cargo.lock` with its registry source and checksum
`e1e4418af2fbd4d0b65621b33311bdd3147f4edc5d6b6b48c33db29e0c3431f1`, without a
Git or local patch override. Its library code is identical to 0.12.0. It keeps
the process-group probe, the anchor-pinned guard group with helper-mediated
delivery, and the waitable-children policy APIs that COR-008 and COR-009 rely
on, together with the guard helper's signal reset and orderly cleanup. Its
native Linux, macOS, and FreeBSD tests, musl build, and public API check passed
for the release commit in
[fork CI run 51847514433](https://github.com/immortal/fork/actions/runs/51847514433).

## Where releases are published

A release is a GitHub release with one archive per platform in
[README.md](README.md#supported-platforms) and a `SHA256SUMS` file. Nothing else
is published for 0.25.0:

- **crates.io** is possible for a workspace, but every crate would be published
  separately and in order, starting with `immortal-core`. That would turn its
  internal API into a public promise and gain little for a set of binaries that
  must be installed together. The crates keep `publish = false`.
- **System packages, Homebrew, and a container image** are tracked separately and
  can be built from the same archives later.

The Linux archives link against glibc, like the binaries under test. A static
musl build would run on more systems but could not resolve service users that come
from a directory service such as LDAP.

## Candidate validation

1. Confirm a clean worktree and review every change since the previous tag.
2. Set one workspace version and keep every crate on `version.workspace = true`.
3. Run the required CI in a validation environment from `AGENTS.md`, the
   FreeBSD cross-check, and a ten-iteration soak.
4. Require green native Linux, macOS, and FreeBSD lifecycle jobs, Security, and
   both fuzz targets for the exact candidate commit.
5. Run `cargo build --workspace --release --locked` and exercise every binary's
   short and long version output from the resulting artifacts.
6. Run `scripts/rehearse-upgrade` to validate the strict
   version 2 example with `immortal --check-config` and an
   `immortaldir --once --dry-run` upgrade rehearsal.
7. Verify that no test or rehearsal leaves a child, process group, socket, lock,
   PID file, runtime directory, or temporary definition behind.
8. Review the breaking-change and rollback instructions, then publish with
   [RELEASING.md](RELEASING.md). GitHub creates the tag on the signed release
   commit. Do not create pre-release tags.

## Security releases

1. Confirm the report in its private GitHub advisory, and fix it in the
   advisory's temporary private fork so that the fix is not public early.
2. Add a regression test that fails without the fix.
3. Run the candidate validation above. For an urgent fix, the maintainer may
   release before the 24-hour campaigns and the canary finish: record that
   decision in VALIDATION.md, and complete them afterward.
4. Publish the release as the next third-number version, then publish the
   advisory with the affected and fixed versions, and request a CVE when users
   need to track it.

Do not publish a crate, tag, GitHub release, package, or announcement from an
agent run unless the maintainer explicitly authorizes that external action.
