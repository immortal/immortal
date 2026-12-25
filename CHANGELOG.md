# Changelog

## [0.25.0]

Immortal is now written in Rust. This release replaces the Go implementation and
does not read its configuration.

### Changed

- Definitions must declare `version: 2`. Follow the
  [migration guide](https://github.com/immortal/immortal/blob/develop/INSTALL.md#definition-migration)
  to convert each one and check it before you switch.
- `immortalctl` and `immortal` use a new control protocol. Install all four
  binaries together, and stop every old supervisor before you start a new one.
- Quoted numbers and booleans are rejected where the schema expects a number or
  a boolean.

### Added

- `immortallog`, a separate program that writes and rotates service logs.
- Release archives for Linux and FreeBSD on x86_64 and aarch64, and for macOS on
  Apple silicon.
