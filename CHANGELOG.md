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
- `immortaldir` ignores `exit_when_done`: a job it starts runs once, and its
  supervisor stays until the definition is removed or the host reboots.
- `immortalctl exit` is refused while the service is stopping, and a halt or TERM
  can no longer be taken back by a later `stop` or `restart`.
- A wrong command line exits with `64` in all four programs, a missing
  `--config` file with `66`, and an unknown account or program with `78`.
- Log files are written as the service's `user`, which needs write access to
  their directory.
- A supervisor whose runtime directory is removed or moved stops its service and
  exits with `75`. Use `immortalctl halt --all` to stop services.
- One `immortaldir` at a time may manage a runtime directory; a second one exits
  with `75`.
- A disabled definition prevents automatic starts. A service an operator started
  under that definition keeps running until stopped.
- A renamed definition starts under its new name only after the old one is
  confirmed deleted, at the second scan.
- Values in `environment` reach the service exactly as they are written. Unquoted
  `NO`, `010`, or `1.0` is no longer read as a YAML boolean or number first.
- One argument or environment entry may hold at most 131071 bytes, which is what
  Linux can execute.
- A definition whose log and PID file, or whose two PID files, are one file is
  refused, also when a symbolic link leads from one to the other.
- Quoted numbers and booleans are rejected where the schema expects a number or
  a boolean.

### Added

- `immortallog`, a separate program that writes and rotates service logs.
- Release archives for Linux and FreeBSD on x86_64 and aarch64, and for macOS on
  Apple silicon.
