# Versioning and support policy

The four Immortal binaries and `immortal-core` are one product with one version
number. Install all four from the same release.

## What a version number promises

Immortal follows [Semantic Versioning](https://semver.org). Until 1.0.0, a
change in the second number may break compatibility and a change in the third
may not:

| Release | May contain |
|---|---|
| `0.25.0` to `0.25.1` | Bug and security fixes. Valid definitions, documented commands, and scripts keep working. |
| `0.25.x` to `0.26.0` | New features and breaking changes, each named in the release notes with what to do about it. |

A security fix may break compatibility in a third-number release when there is no
safe alternative. Its release notes say so first.

These are covered by the promise:

- command-line options, their meaning, and documented exit codes;
- the `version: 2` configuration schema, including which values it accepts;
- `immortalctl --output json` and `immortallog archives -o json` fields. New
  fields may appear in any release, so ignore those you do not know;
- control between `immortalctl` and a running `immortal` of the same `0.x`
  series.

These are not covered: log and diagnostic wording, table layout, files inside the
runtime directory, the private protocol between a supervisor and its broker, and
the Rust API of `immortal-core`.

The configuration schema and the control protocol carry their own version. A
program that meets a version it does not know refuses it instead of guessing.

## Moving to 1.0.0

1.0.0 follows once the command line, configuration, and control protocol have
stayed compatible through real use. From then on, breaking any of them requires a
new major version.

## Supported releases

Only the latest release receives fixes. There are no maintenance branches for
earlier `0.x` series: upgrade to get a fix. When 0.25.0 is published, it replaces
the Go releases, and 0.24.7 and earlier receive no further fixes.

## Rust version

Releases build with the Rust version pinned in `rust-toolchain.toml`, which
matches `rust-version` in `Cargo.toml`. It may rise in a second-number release.
A third-number release raises it only when a security fix requires it.
The FreeBSD aarch64 archive is the exception: it uses the Rust compiler FreeBSD
packages, which may be newer.

## Release numbers

Releases are tagged with the plain version, such as `0.25.0`; Go releases 0.24.6 and
0.24.7 used a `v` prefix. There are no pre-release tags, and a published
version is never replaced: a mistake is corrected by the next version.
[RELEASE.md](RELEASE.md) describes what a release must prove first.
