# Installing Immortal

This guide installs, upgrades, and removes Immortal on Linux, FreeBSD, and macOS.
[RELEASE.md](RELEASE.md) says which release gates are met.

1. [Get a release archive](#get-a-release-archive) and verify it, or
   [build from source](#build-from-source).
2. Coming from the Go release, [convert the definitions](#definition-migration)
   first.
3. Follow the section for your platform: [Linux](#linux-systemd),
   [FreeBSD](#freebsd-rcd), or [macOS](#macos-launchd).

Run the commands in the platform sections as root, from the unpacked archive or
the source checkout.

Become root with `sudo -i`, then change to that directory again. `sudo` works for
a single command too; root's own home is used even where `sudo` keeps the
caller's `HOME`, as on macOS.

## Get a release archive

Archives are published on the
[releases page](https://github.com/immortal/immortal/releases) from version 0.25.0
on. Until that release is out, build from source. Pick the target for the host:

| Host | Target |
|---|---|
| Linux, glibc 2.28 or later | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` |
| FreeBSD 14.5 or later | `x86_64-unknown-freebsd`, `aarch64-unknown-freebsd` |
| macOS, Apple silicon | `aarch64-apple-darwin` |

Download the archive and the checksums into an empty directory. On FreeBSD, use
`fetch` in place of `curl -fLO`:

```sh
version=0.25.0
target=x86_64-unknown-linux-gnu
url=https://github.com/immortal/immortal/releases/download/$version
curl -fLO "$url/immortal-$version-$target.tar.gz"
curl -fLO "$url/SHA256SUMS"
```

### Verify the archive

The checksum shows that the download is complete and unchanged. The command must
print `OK` for the archive. On macOS, use `shasum -a 256` in place of `sha256sum`:

```sh
sha256sum --check --ignore-missing SHA256SUMS
```

The checksums come from the same place as the archive, so they do not prove who
built it. The build provenance attestation does: it ties the archive to this
repository's release workflow. Check it with the
[GitHub CLI](https://cli.github.com), which needs a login:

```sh
gh attestation verify "immortal-$version-$target.tar.gz" \
  --repo immortal/immortal \
  --signer-workflow immortal/immortal/.github/workflows/release.yml
```

The archive can be verified on another machine and then copied to the host. Do
not install it if either check fails, and report it as [SECURITY.md](SECURITY.md)
describes. Then unpack it:

```sh
tar -xzf "immortal-$version-$target.tar.gz"
cd "immortal-$version-$target"
```

The macOS executables are not signed with an Apple developer certificate. macOS
may refuse to run them when a browser downloaded the archive; `curl` does not add
the mark which causes that.

## Build from source

Validate and build the complete version-locked workspace natively, on the target
host or on a dedicated VM of the same platform, as described in
[AGENTS.md](AGENTS.md#required-validation):

```sh
just ci
cargo build --workspace --release --locked
```

On FreeBSD, build on the oldest release you deploy to. A native build on 14.5 or
later watches definitions through inotify, which older releases do not have.

The install commands below expect the four executables in the current directory,
as in an archive. After a source build, copy them out of `target/release` first:

```sh
cp target/release/immortal target/release/immortaldir \
  target/release/immortallog target/release/immortalctl .
```

A development-container build keeps its artifacts in the container's
`CARGO_TARGET_DIR` volume instead, so it does not produce them on the host.

## Install the executables

Before upgrading, record the path and full version output of each installed
executable, including the source revision when available. Keep the previous
package or release artifacts outside the paths you will overwrite, along with
the original service definitions. For a package-managed installation, check
that the previous package is available to reinstall through the same package
manager.

Install all four executables from the same commit. `immortal`, `immortaldir`,
and `immortallog` belong together in the system administrator path;
`immortalctl` may also be installed in a normal user path. A supervisor runs
its default file adapter from its own directory, so `immortallog` must sit
beside `immortal` unless every definition names a `log_adapter`; otherwise a
service with a local `log` file never starts while its logger retries. Stop and
halt work in that state, and `immortaldir` applies a corrected definition.

```sh
install -d -m 0755 /usr/local/sbin /usr/local/bin
install -m 0755 immortal /usr/local/sbin/immortal
install -m 0755 immortaldir /usr/local/sbin/immortaldir
install -m 0755 immortallog /usr/local/sbin/immortallog
install -m 0755 immortalctl /usr/local/bin/immortalctl
```

Confirm that every long version reports the same package version and source
revision before starting services:

```sh
/usr/local/sbin/immortal --version
/usr/local/sbin/immortaldir --version
/usr/local/sbin/immortallog --version
/usr/local/bin/immortalctl --version
```

## How an upgrade works

Supervisors run independently of the directory manager. Replacing the executables
and restarting the manager therefore interrupts no service: each running
supervisor keeps the program it was started with, and the new `immortalctl`
controls it. To move the services to the new version too, stop the manager, halt
every service, and start the manager again. Each platform section gives both
steps. Read the [changelog](CHANGELOG.md) before every upgrade.

That holds within one `0.x` series, such as from `0.25.0` to `0.25.1`. Between
series, as from `0.25.x` to `0.26.0`, the new `immortalctl` may not control a
supervisor of the old one, and neither would the halt at system shutdown. Unless
the changelog says that the two work together, stop the manager and halt every
service with the installed `immortalctl` **before** you replace the executables.

This applies between Rust releases. The Go release needs the
[definition migration](#definition-migration), which stops the old installation.

## Definition migration

The Rust implementation accepts only strict `version: 2` definitions. It does
not read the unversioned Go format. Convert definitions into a separate
directory while the old installation keeps running, then validate every
converted file and preview the directory plan without mutating runtime state:

```sh
definitions=/usr/local/etc/immortal   # /etc/immortal on Linux
for definition in "$definitions"/*.yml; do
  immortal --config "$definition" --check-config > /dev/null ||
    echo "invalid: $definition"
done
immortaldir --once --dry-run "$definitions"
```

Run the check on the target host: validation confirms host state such as an
existing `working_directory` and `user`, and `--check-config` exits `78` for an invalid
definition. The dry-run previews the plan a real pass would apply, without
touching runtime state: it withholds the start of a service whose requirement
is missing or invalid, exits `79` when a service could not be scheduled, and
otherwise exits `78` when it skipped an invalid definition, with the reason on
standard error. Exit `0` means every definition was accepted and scheduled.

Before starting the new directory manager, stop the old installation completely
and keep its files available for rollback. Supervisors run independently of the
directory manager, so stopping the old manager leaves its services running, and
the new manager neither sees nor controls them: it would start a second copy of
each. Stop the old manager first, so that it cannot start services again, then
halt them with the old `immortalctl` before replacing it:

```sh
immortalctl halt '*'
immortalctl status
```

`halt '*'` also halts the calling user's own services under `$HOME/.immortal`.
Continue once the old `status` lists no service.

The format change is not a field-renaming exercise. The Rust supervisor uses
owned children, process groups, monotonic generations, bounded hooks, and exact
argv. A legacy reader would otherwise imply behavioral compatibility with
contracts which were deliberately replaced.

| Go definition | Version 2 definition | Migration decision |
|---|---|---|
| `cmd` scalar | `command` argv | Split arguments explicitly; add `/bin/sh -c` only when shell evaluation is intentional. |
| `cwd`, `env`, `user` | `working_directory`, `environment`, `user` | `env` remains an input alias for `environment`; select `environment_mode: inherit` or `clear` deliberately. |
| `wait` | `start_delay_seconds` and restart backoff | The old delay applied before every launch; v2 separates the first start from crash-loop delay. |
| `retries` | `restart` policy and limits | Review success codes, terminal behavior, and retry, elapsed, or burst limits. |
| `require` | `requires` plus readiness | Dependencies are validated as a graph and gate on Ready. |
| `require_cmd` | `start_condition` | Use exact argv, a deadline, and independent backoff instead of an implicit unbounded shell command. |
| `post_exit` | `post_exit` command hook | Use exact argv and a deadline; read result context from the documented environment. |
| `log`, `stderr`, `logger` | `log` plus `logger` | `log` retains local files; one top-level logger argv receives both streams. Both now run as `user`, which must be able to write to the log directory: `install -d -o www /var/log/api`. |
| `pid.parent`, `pid.child` | `pid_files.supervisor`, `pid_files.main` | These files are atomic observation output, never process identity. |
| `pid.follow` | foreground or descriptor tracking | There is intentionally no PID-adoption translation. |

Write numbers and booleans without quotes. A quoted value is a string, so
`start_delay_seconds: "2"` and `enabled: "true"` are rejected with the line and
column of the value. Check definitions produced by templates in particular.
Environment values are text and are kept as they are written, quoted or not.

The Go `pid.follow` path read a numeric PID written by the application and then
treated that number as the live service. A stale or replaced file and PID reuse
can redirect observation or a signal to an unrelated process, and a
self-daemonized process is no longer an owned child which Immortal can reliably
wait for and reap. Version 2 therefore keeps normal services as broker-owned
foreground children. Control requests name a monotonic generation, while the
broker resolves the actual child and process group.

Applications which cannot remain in the foreground must use the explicit
descriptor-tracking contract. Immortal gives the launched generation
`IMMORTAL_LIFETIME_FD`; application forks inherit that capability, and its final
close—not a PID-file value—ends the logical generation. Because no background
PID is adopted, bounded stop and reload hooks provide application control. See
the complete [descriptor-tracking example and lifecycle](README.md#descriptor-tracking).

A representative legacy definition:

```yaml
---
cmd: /usr/local/bin/api --foreground
cwd: /srv/api
env:
  APP_ENV: production
wait: 2
retries: 3
log:
  file: /var/log/api.log
  age: 86400
  num: 7
  size: 1
```

becomes an explicit version 2 definition:

```yaml
---
version: 2
command: [/usr/local/bin/api, --foreground]
working_directory: /srv/api
environment:
  APP_ENV: production
environment_mode: inherit
start_delay_seconds: 2
restart:
  policy: always
  limits:
    max_retries: 3
log:
  file: /var/log/api.log
  age: 1d
  keep: 7
  size: 1MiB
```

`max_retries: 3` permits the initial start plus three restarts. Its default
terminal behavior is a persistent `Failed` supervisor; add
`exit_when_done: true` when a supervisor started by `immortal` should instead
clean up and exit with a failure status after exhausting the limit.
`immortaldir` ignores that field and keeps the supervisor.

`immortal --check-config` validates and emits canonical v2 only; it does not
guess at an unversioned definition or modify its input. It accepts `env` as an
alias but emits `environment`. For an incremental logging migration inside a
strict `version: 2` document, `num` is a deprecated alias for `keep`, bare `age`
values mean seconds, bare `size` values mean MiB, and top-level `stderr` is a
deprecated alias for a selected stderr file:

```yaml
---
version: 2
command: [/usr/local/bin/api, --foreground]
log:
  file: /var/log/api.log
  age: 86400
  num: 7
  size: 1
stderr:
  file: /var/log/api.err
```

The canonical output makes the split and units explicit:

```yaml
---
version: 2
command: [/usr/local/bin/api, --foreground]
log:
  stdout:
    file: /var/log/api.log
    age: 1d
    keep: 7
    size: 1MiB
  stderr:
    file: /var/log/api.err
```

Use `logger: [/usr/bin/logger, -t, api]` independently or alongside `log`.
Unlike nested local routes, the single logger always receives both stdout and
stderr. Review each rewritten definition before placing it in the candidate
directory.

The direct-command CLI accepts `-e DIR` and `--env-dir DIR`. It snapshots each
regular file's first line before daemonization, applies those values after the
inherited environment, and fails on unreadable, changing, malformed, or
unbounded regular input. The option cannot be combined with `--config`; use the
v2 environment map in definitions.

The Rust CLI accepts `-l FILE`/`--logfile FILE` for a combined local file and
long-only `--logger PROGRAM [ARGUMENTS]... -- SERVICE [ARGUMENTS]...` for one
exact external logger argv. They may coexist, preserve the Go logfile defaults
of 1 MiB and seven archives, and conflict with `--config`:

```sh
immortal -f -n api \
  --logfile /var/log/api.log \
  --logger /usr/bin/logger -t api \
  -- /usr/local/bin/api --foreground
```

The historical `--log-file`, `-logger`, and `--follow-pid` spellings remain
rejected. The historical `-name service` form becomes `-n service` or
`--name service`; the exact `-name` token is rejected rather than being misread
as `-n ame`. The old `-n` foreground shorthand becomes `-f` or `--foreground`.
A direct command requires either that name or an exact `--control-dir`.

The Rust prototype's `.immortal-archive.<time>.<pid>.<sequence>` names are not
migrated. New rotations use
`<file>.@<unix-nanoseconds>.<immortallog-pid>.<sequence>`; old prototype files
remain untouched and do not count toward retention. After selecting a live log
path, inspect only its new archive namespace with:

```sh
immortallog archives /var/log/api.log
immortallog archives -o json /var/log/api.log
```

The table converts rotation time to UTC. JSON also retains the exact Unix
nanoseconds as a string. The compact `@` marker does not imply TAI64N or
multilog-compatible `.s`/`.u` processing states.

Without `--control-dir`, config filenames provide the service identity
(`api.yml` becomes `api`) and named direct commands use the supplied name.
Both resolve below an automatically created, owner-only `$HOME/.immortal`.
Unsafe or hidden names are rejected rather than sanitized, and there is no
PID-based fallback. There is no PID-following replacement; use a foreground
command or the descriptor-tracking contract described above.

Before the first Rust launch, restrict an existing Go-era user root if needed:

```sh
chmod 700 "$HOME/.immortal"
```

Immortal creates a missing root with that mode and refuses an existing root
owned by another account, writable or readable by group/other, or itself a
symbolic link. Symlinked home-directory ancestors remain supported when the
resolved home belongs to the effective user and is not group/world writable.
The final control-socket pathname is also rejected before creating runtime
state when it exceeds the portable 103-byte Unix-socket limit.

Before migrating local definitions, the repository example provides a bounded
rehearsal which must print canonical configuration followed by a `START` plan:

```sh
immortal --config examples/services/sleep.yml --check-config
immortaldir --once --dry-run examples/services
```

`immortaldir` refuses a group- or world-writable definitions directory, which a
checkout created under umask 002 produces; run `chmod go-w examples/services`
first, or run `scripts/rehearse-upgrade`, which plans a private copy.

Treat runtime directories as disposable observation state, not configuration.
For `immortaldir`, use `/run/immortal` on Linux and `/var/run/immortal` on
FreeBSD; the service manager recreates these ephemeral roots after boot. macOS
uses the persistent `/private/var/db/immortal/run`. Do not use the symlinked
`/var/run` spelling on Linux because runtime roots must be canonical. Never copy sockets, locks, PID files, or
`.definitions` snapshots from the Go installation. Do not run old and new
directory managers against the same definitions or runtime root.

## FreeBSD rc.d

### Install on FreeBSD

[Install the executables](#install-the-executables), then the two `rc.d` scripts
and a definitions directory:

```sh
install -d -m 0755 /usr/local/etc/rc.d /usr/local/etc/immortal
install -m 0555 contrib/freebsd/immortaldir contrib/freebsd/immortal_halt \
  /usr/local/etc/rc.d/
```

Put the definitions into `/usr/local/etc/immortal`, check them as described under
[Definition migration](#definition-migration), and start the manager:

```sh
sysrc immortaldir_enable=YES immortal_halt_enable=YES
service immortal_halt start
service immortaldir start
immortalctl status
```

### Upgrade on FreeBSD

[Install the new executables](#install-the-executables) and `rc.d` scripts over
the old ones, then restart the manager. Services keep running. To
another `0.x` series, [halt them first](#how-an-upgrade-works):

```sh
install -m 0555 contrib/freebsd/immortaldir contrib/freebsd/immortal_halt \
  /usr/local/etc/rc.d/
service immortaldir restart
```

To move the services to the new version, which stops and starts each of them:

```sh
service immortaldir stop
service immortal_halt stop
service immortaldir start
```

### Remove from FreeBSD

Stop the manager before the services, and continue only when `status` lists none:

```sh
service immortaldir stop
service immortal_halt stop
immortalctl status
```

```sh
sysrc -x immortaldir_enable immortal_halt_enable
rm /usr/local/etc/rc.d/immortaldir /usr/local/etc/rc.d/immortal_halt
rm /usr/local/sbin/immortal /usr/local/sbin/immortaldir \
  /usr/local/sbin/immortallog /usr/local/bin/immortalctl
rm -r /var/run/immortal
```

Remove any other `immortaldir_` or `immortal_halt_` setting you added to
`rc.conf`. The definitions in `/usr/local/etc/immortal` and the service logs are
yours to keep or delete.

### How the FreeBSD scripts work

[The example rc.d script](contrib/freebsd/immortaldir) uses FreeBSD
`daemon(8)` with a supervisor PID file and restart delay so `rc.subr` can stop the
manager rather than its child. TERM is forwarded to `immortaldir`,
which shuts down and reaps only its launcher broker; independently daemonized
service supervisors continue running.

These are its settings in `rc.conf` with their defaults, except that the manager
is disabled by default:

```sh
sysrc immortaldir_enable=YES
sysrc immortaldir_definitions=/usr/local/etc/immortal
sysrc immortaldir_runtime_dir=/var/run/immortal
sysrc immortaldir_supervisor=/usr/local/sbin/immortal
sysrc immortaldir_manager=/usr/local/sbin/immortaldir
sysrc immortaldir_pidfile=/var/run/immortaldir.pid
sysrc immortaldir_restart_delay=1
```

The pre-start hook recreates the runtime root with mode `0755` after boot. The
definitions directory must already exist, and must be owned by `root` or the
user `immortaldir` runs as with no group or world write permission — mode
`0755` or stricter. Create it with an explicit mode rather than relying on the
umask; a directory left group writable is rejected at startup. Adjust the
`REQUIRE` line locally if
the definitions filesystem has additional mount ordering requirements.

Because `rc.shutdown` stops only the manager, a system shutdown would leave
the supervisors and their services running until the final step, which
signals every remaining process and allows only a short fixed time.
[The companion script](contrib/freebsd/immortal_halt) prevents that. It does
nothing at start. `rc.shutdown` stops scripts in the reverse of their
start order, and this one starts before the manager and after the network and
the file systems, so at shutdown it runs after the manager is gone and while
both are still available. It runs `immortalctl halt --all`, so every service
gets its ordered, graceful stop. Restarting or stopping `immortaldir` alone
leaves it, and the running services, untouched; `service immortal_halt stop`
by hand halts every service. Set `immortal_halt_runtime_dir` if the manager
uses a runtime root other than `/var/run/immortal`. Services are halted one
after another: `immortal_halt_timeout`, 30 seconds by default, is how long
each one may take, including a stop hook; a probe before and a last look after
can take six seconds more, so N services need at most N × (timeout + 6) seconds.
`rc.shutdown` ends the whole shutdown sequence after `rcshutdown_timeout`
seconds, 90 by default, which covers two services that each use their whole
budget. Raise `rcshutdown_timeout` in `rc.conf`, or lower the timeout, to fit
your service count. A host where `immortaldir` never ran has no runtime
directory and the halt fails with `78`; `sysrc immortal_halt_enable=NO`
opts out.

## Linux systemd

### Install on Linux

[Install the executables](#install-the-executables), then the two units and a
definitions directory. Review the paths in the units if yours differ:

```sh
install -m 0644 contrib/systemd/immortaldir.service \
  contrib/systemd/immortal-halt.service /etc/systemd/system/
install -d -m 0755 /etc/immortal
systemctl daemon-reload
```

Put the definitions into `/etc/immortal`, check them as described under
[Definition migration](#definition-migration), and start the manager:

```sh
systemctl enable --now immortal-halt immortaldir
immortalctl status
```

### Upgrade on Linux

[Install the new executables](#install-the-executables) and units over the old
ones, then restart the manager. Services keep running. To
another `0.x` series, [halt them first](#how-an-upgrade-works):

```sh
install -m 0644 contrib/systemd/immortaldir.service \
  contrib/systemd/immortal-halt.service /etc/systemd/system/
systemctl daemon-reload
systemctl restart immortaldir
```

To move the services to the new version, which stops and starts each of them:

```sh
systemctl stop immortaldir
systemctl stop immortal-halt
systemctl start immortaldir
```

Starting `immortaldir` starts the companion again.

### Remove from Linux

Stop the manager before the services, and continue only when `status` lists none:

```sh
systemctl stop immortaldir
systemctl stop immortal-halt
immortalctl status
```

```sh
systemctl disable immortaldir immortal-halt
rm /etc/systemd/system/immortaldir.service \
  /etc/systemd/system/immortal-halt.service
systemctl daemon-reload
rm /usr/local/sbin/immortal /usr/local/sbin/immortaldir \
  /usr/local/sbin/immortallog /usr/local/bin/immortalctl
rm -r /run/immortal
```

The definitions in `/etc/immortal` and the service logs are yours to keep or
delete.

### How the Linux units work

In [the example unit](contrib/systemd/immortaldir.service),
`KillMode=process` is deliberate: restarting the
directory manager must not kill service supervisors in the same cgroup. The
unit creates `/run/immortal` before startup but does not remove it on manager
shutdown.

Because systemd stops only the manager, a system shutdown would leave the
supervisors and their services running until its final step, which signals
every remaining process after the network and other units are already down,
and allows only a short fixed time.
[The companion unit](contrib/systemd/immortal-halt.service) prevents that. It does
nothing at start. At shutdown it stops after the manager and before the network, and runs
`immortalctl halt --all`, so every service gets its ordered, graceful stop
while the system is still up. Restarting or stopping `immortaldir` alone
leaves it, and the running services, untouched; stopping `immortal-halt` by
hand halts every service. Services are halted one after another: `--timeout`
in its `ExecStop` (30 seconds) is how long each one may take, including a stop
hook; a probe before and a last look after can take six seconds more, so N
services need at most N × (timeout + 6) seconds. `TimeoutStopSec` bounds the whole command,
after which systemd continues the shutdown regardless; its 180 seconds cover
five services that each use their whole budget. Raise it, or lower `--timeout`,
to fit your service count, and raise both for a service whose stop hook is
allowed longer. If `immortaldir` never ran on a host, the runtime directory
does not exist and the halt exits `78`, shown as a failed unit while shutdown
continues. `systemctl disable` does not stop `immortaldir.service` from
pulling the companion in; `systemctl mask immortal-halt` opts out. With the
companion installed the manager starts after `network.target` instead of right
after the local file systems; that target does not wait for an address, so a
service that needs connectivity still has to handle its absence at boot.

## macOS launchd

### Install on macOS

[Install the executables](#install-the-executables), then the LaunchDaemon, its
runtime directory, and a definitions directory:

```sh
install -d -m 0755 /private/var/db/immortal /private/var/db/immortal/run
install -d -m 0755 /usr/local/etc/immortal
install -m 0644 contrib/launchd/run.immortal.immortaldir.plist \
  /Library/LaunchDaemons/
```

Put the definitions into `/usr/local/etc/immortal`, check them as described under
[Definition migration](#definition-migration), and start the manager:

```sh
launchctl bootstrap system /Library/LaunchDaemons/run.immortal.immortaldir.plist
immortalctl status
```

### Upgrade on macOS

Stop the manager. `bootout` can return before launchd has removed the job, and
starting it again would then fail, so wait for it. Services keep running:

```sh
launchctl bootout system/run.immortal.immortaldir
while launchctl print system/run.immortal.immortaldir > /dev/null 2>&1; do
  sleep 1
done
```

To move the services to the new version, which stops and starts each of them, halt
them now with `immortalctl halt --all`. Moving to another `0.x` series
[needs that](#how-an-upgrade-works). Then
[install the new executables](#install-the-executables) and start the manager:

```sh
install -m 0644 contrib/launchd/run.immortal.immortaldir.plist \
  /Library/LaunchDaemons/
launchctl bootstrap system /Library/LaunchDaemons/run.immortal.immortaldir.plist
```

### Remove from macOS

Stop the manager as for an upgrade, then halt the services. Continue only when
`status` lists none:

```sh
immortalctl halt --all
immortalctl status
```

```sh
rm /Library/LaunchDaemons/run.immortal.immortaldir.plist
rm /usr/local/sbin/immortal /usr/local/sbin/immortaldir \
  /usr/local/sbin/immortallog /usr/local/bin/immortalctl
rm -r /private/var/db/immortal
rm /var/log/immortaldir.out.log /var/log/immortaldir.err.log
```

The definitions in `/usr/local/etc/immortal` and the service logs are yours to
keep or delete.

### How the LaunchDaemon works

The runtime directories must be owned by root and not writable by the group. Use
the exact spelling `/private/var/db/immortal/run`: `/var` is a symlink on macOS,
and runtime roots must be canonical. The persistent `/private/var/db` runtime root
avoids relying on `/var/run` surviving a reboot, which matters because launchd has
no pre-start hook to recreate one. It is also the macOS system root `immortalctl`
discovers automatically, so the shipped daemon needs no `--runtime-dir` on the
client side.

`AbandonProcessGroup` in
[the example LaunchDaemon](contrib/launchd/run.immortal.immortaldir.plist) is
deliberate because service supervisors are independent of the directory-manager
job. launchd has no counterpart to the shutdown companions on Linux and FreeBSD:
halt the services by hand before a shutdown when they need an ordered stop. macOS
is supported as best effort and is not a server target, so validate these
semantics on the target release before relying on them.

## Rollback

Stop only the new directory manager first. Its supervisors and services keep
running. When returning to the Go release, always halt them with the new
`immortalctl` before replacing it, because the Go manager cannot see them and
would start a second copy of each service:

```sh
immortalctl --runtime-dir /run/immortal halt --all
```

Use `/var/run/immortal` on FreeBSD and `/private/var/db/immortal/run` on macOS.

When returning to an earlier Rust build of the same `0.x` series, halt them only if
the managed services must also stop. For a build of another series, halt them first
with the `immortalctl` still installed, because the earlier one may not control
them.

Preserve the strict definitions for diagnosis, remove only runtime entries
proven inactive, then restore the previous release to its recorded paths using
its original installation method. Run the restored manager against the
definitions it used before the upgrade: after a definition migration those are
the untouched originals, not the converted directory. Check the restored
executables against the pre-upgrade inventory and take out of service whatever
only the candidate installed. An extra executable can be removed. A shutdown
companion left enabled runs the restored `immortalctl` at shutdown with options
a previous release may not accept, so opt out of it as the FreeBSD and Linux
sections describe. When the previous release used the four-executable layout
above, compare each executable's full version output with its own pre-upgrade
record before restarting the directory manager. Never use PID-file contents as
authority for cleanup.
