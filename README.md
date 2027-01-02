# immortal

Immortal is a focused Unix process supervisor for Linux, macOS, and FreeBSD. It
does not replace the host init system or run as PID 1. The host starts
`immortaldir`; Immortal then reconciles service definitions and owns each
configured application process group.

```text
OS init (PID 1)
    `-- immortaldir
          |-- immortal: api ---- supervised process group
          |                       `-- supervised logger pipeline
          |-- immortal: worker
          `-- immortal: database

immortalctl -------- authenticated local control --------> immortal
```

> [!IMPORTANT]
> The Rust rewrite is a release candidate, not a drop-in replacement for the Go
> release and not yet declared production-ready. Release claims require the
> retained evidence in [VALIDATION.md](VALIDATION.md) and [RELEASE.md](RELEASE.md).

The Go implementation remains on `master` as a read-only requirements reference.
Rust development happens on `develop`: branch from it and open pull requests
into it. The maintainer prepares work on `sandbox`. Rust accepts only strict
`version: 2` definitions and uses a new bounded control protocol.

## Quick start

Build and validate inside the
[development container](.devcontainer/README.md), which needs only rootless
Podman and [sshpod](https://www.sshpod.com) on the host:

```sh
scripts/dev-up
scripts/dev-ssh cargo build --workspace --locked
scripts/dev-ssh chmod go-w examples/services
scripts/dev-ssh cargo run --quiet --locked -p immortal -- \
  --config examples/services/sleep.yml --check-config
scripts/dev-ssh cargo run --quiet --locked -p immortaldir -- \
  --once --dry-run examples/services
```

Run the example supervisor in one terminal and inspect it from another:

```sh
scripts/dev-ssh examples/run-immortal.sh
scripts/dev-ssh examples/run-immortalctl.sh
scripts/dev-ssh examples/run-immortalctl.sh halt sleep
```

See [INSTALL.md](INSTALL.md) for installation, verification, upgrade,
removal, init-system integration, definition migration, and rollback.

## Documentation map

| Document | Purpose |
|---|---|
| [README.md](README.md) | Operator overview, configuration, logging, runtime, and CLI contracts |
| [INSTALL.md](INSTALL.md) | Installation, verification, upgrade, removal, init integration, migration, and rollback |
| [DESIGN.md](DESIGN.md) | Architecture, ownership boundaries, and process-safety rationale |
| [TRACEABILITY.md](TRACEABILITY.md) | Public contract to automated test mapping |
| [VALIDATION.md](VALIDATION.md) | Correctness, resilience, performance, and platform evidence |
| [VERSIONING.md](VERSIONING.md) | Compatibility promise and supported releases |
| [SECURITY.md](SECURITY.md) | Private vulnerability reporting |
| [RELEASE.md](RELEASE.md) | Evidence a commit needs before release |
| [RELEASING.md](RELEASING.md) | How to prepare, rehearse, and publish a release |
| [CHANGELOG.md](CHANGELOG.md) | Notes for each release |
| [AGENTS.md](AGENTS.md) | Mandatory contributor and coding-agent rules |
| [AI_POLICY.md](AI_POLICY.md) | Responsibility and authorship of AI-assisted contributions |
| [FreeBSD.md](FreeBSD.md) | FreeBSD process-reaping model, nested reapers, and a runnable reproducer |

## Safety model

- Before daemonization or any process-broker fork, `immortal` and `immortaldir`
  restore inherited ignored `SIGCHLD` (or `SA_NOCLDWAIT`) to the default
  disposition so exited children remain waitable. Correction emits one warning;
  an already waitable policy, including a valid installed handler, is left
  unchanged. This process hygiene runs in `immortal-core` before children or
  runtime threads exist, through one idempotent policy boundary shared by the
  executor and direct broker startup, so a second call emits no duplicate
  warning. Correction failure aborts startup before creating a broker
  (`immortaldir` reports OS-error exit 71). Cleanup refuses broker PID signals
  if policy or exact-child ownership has been lost. Embedders must preserve
  exclusive policy and reaping ownership throughout supervision.
- The process broker remains the direct parent and sole reaper of managed
  children, and where the platform supports it also reaps descendants orphaned
  inside its subtree so they never leak to init. If the broker is force-killed,
  the supervisor acts as a backing reaper for the orphaned subtree; on FreeBSD
  this requires acquiring the role before forking the broker (see
  [FreeBSD.md](FreeBSD.md)). Tokio starts only after required fork and
  daemonization boundaries.
- A service generation is identified by a monotonic generation, never by a PID
  file or signal-0 probe.
- Each foreground generation owns a process group; lifecycle cleanup targets the
  owned group and broker loss triggers bounded containment. The broker waits,
  bounded and fail-closed, until every group it killed has no member left
  before it exits, so nothing it owned reparents to the supervisor.
- PID files are observation-only metadata: one that cannot be written while the
  service runs is reported and changes nothing else.
- Foreground execution is preferred. Self-daemonizing software requires explicit
  descriptor tracking and lifecycle hooks; numeric PID adoption is unsupported.
- Logger processes are supervised independently over broker-owned pipes with
  lossless kernel backpressure.
- Control uses a bounded, versioned, authenticated Unix-socket protocol.
- Filesystem notifications are hints; complete reconciliation scans remain
  authoritative.

Detailed process-broker, ownership, containment, and module invariants live in
[DESIGN.md](DESIGN.md). Their automated coverage is indexed in
[TRACEABILITY.md](TRACEABILITY.md).

## Components and architecture

- `immortal-core`: reusable configuration, process, supervision, logging,
  control-protocol, reconciliation, and platform behavior.
- `immortal`: daemonize and supervise one service.
- `immortalctl`: inspect supervisors, change desired state, and deliver signals.
- `immortaldir`: reconcile a directory of service definitions.
- `immortallog`: minimal, replaceable stdin-to-file adapter with bounded-memory
  streaming, rotation, retention, timestamps, optional raw byte pass-through,
  and archive inspection.

```mermaid
flowchart TB
    init["Operating-system init<br/>rc, init, or systemd"]

    subgraph binaries["Immortal workspace binaries"]
        dir["immortaldir<br/>definition discovery and reconciliation"]
        daemon["immortal<br/>one service supervisor"]
        ctl["immortalctl<br/>status, lifecycle, and signals"]
        log["immortallog<br/>replaceable file adapter"]
    end

    core["immortal-core<br/>configuration · supervision · process broker<br/>control protocol · readiness · logging model<br/>reconciliation · PID files · platform behavior"]
    fork["fork crate<br/>fork/exec · daemonization · guarded process groups<br/>signals · descriptors · child waiting"]
    kernel["Unix kernel<br/>Linux · macOS · FreeBSD"]
    service["Managed service and logger processes"]

    daemon -->|Cargo dependency| core
    ctl -->|Cargo dependency| core
    dir -->|Cargo dependency| core
    log -->|Cargo dependency| core
    core -->|only direct fork consumer| fork
    fork -->|reviewed Unix operations| kernel

    init -.->|starts| dir
    dir -.->|checked launch and reconciliation| daemon
    ctl -.->|authenticated Unix control socket| daemon
    daemon -.->|broker owns, signals, and reaps| service
    service -.->|configured stdout/stderr route| log
```

Solid arrows are Rust/Cargo dependencies. Dashed arrows are runtime
relationships. CLI crates never call `fork` directly: all process behavior
crosses the `immortal-core::process` boundary.

### CLI organization

Every executable uses the same per-action flow:

```text
src/bin/<name>.rs
  -> cli::start
      -> commands
      -> dispatch
      -> actions::Action
  -> exhaustive Action match
      -> actions::<action>::execute
      -> immortal-core
  -> shared completion and exit mapping
```

| Layer | Responsibility |
|---|---|
| `commands` | Define Clap syntax, defaults, conflicts, and help text |
| `dispatch` | Convert parsed matches into the typed `actions::Action` contract |
| `actions.rs` | Own `Action`, shared action inputs, and typed action errors |
| `actions/<action>.rs` | Execute one distinct behavior with typed inputs |
| `src/bin/<name>.rs` | Exhaustively route each action and preserve its exit class |
| `immortal-core` | Own reusable process, protocol, logging, and supervision behavior |

`commands`, `dispatch`, and `start` remain private implementation modules.
Keeping one action per file makes a CLI path easy to trace and lets dispatch,
handler, and black-box routing tests cover separate boundaries. The exhaustive
match belongs in the named binary rather than a central `actions::execute`
function, so adding an action fails to compile until its executable route is
wired.

Entrypoints stay synchronous. An action may create a Tokio runtime only after
the required daemon, broker, signal, and descriptor setup. Binary matches remain
declarative and contain no configuration parsing, runtime construction,
transport, process, logging, or supervision policy.

Every executable's `--version` output includes the shared package version and
the full source commit, for example `immortal 0.1.0 - 446209f...`. Builds made
without Git metadata report `unknown` instead of failing. The build script
watches the active Git HEAD and symbolic ref, including linked-worktree common
metadata, so an incremental build cannot retain a revision from an earlier
commit. The short `-V` form prints only the executable name and package version,
such as `immortal 0.1.0`.

## Supported platforms

| Platform | Architecture | Release archive | Evidence |
|---|---|---|---|
| Linux with glibc 2.28 or later | x86_64 | Yes | CI and release campaigns |
| Linux with glibc 2.28 or later | aarch64 | Yes | CI |
| FreeBSD 14.5 or later | x86_64 | Yes | CI and release campaigns, all on FreeBSD 15; built, installed, and run on 14.5 |
| FreeBSD 14.5 or later | aarch64 | Yes | Built, installed, and run under emulation only |
| macOS, latest release | Apple silicon | Yes, best effort | CI; not a server target |

The test suite does not run on FreeBSD aarch64: only an emulated machine is
available for it, which is too slow for tests that depend on timing. macOS on Intel
is not supported.

## Compatibility and upgrade policy

The Rust rewrite is a new major generation, not a drop-in replacement for the
Go release. It accepts one configuration schema only: the strict document with
`version: 2`. Unversioned Go YAML and every other version fail validation; there
is no runtime migration or compatibility parser. Operators must deliberately
rewrite and validate definitions before upgrading.

Selected Go CLI spellings remain aliases where they are unambiguous and safe.
This convenience does not imply configuration, control-protocol, process, or
behavioral compatibility. Intentional changes are documented and tested.
[VERSIONING.md](VERSIONING.md) says what a version number promises and which
releases receive fixes. Report vulnerabilities privately, as
[SECURITY.md](SECURITY.md) describes.

The evidence required for resilience, comparative performance, and release
claims is tracked in [VALIDATION.md](VALIDATION.md). A checked implementation
item is not by itself production or superiority evidence.

| Contract | Rust policy |
|---|---|
| Go CLI spellings | Preserve only unambiguous operational aliases; reject removed behavior |
| Unversioned Go `.yml` definitions | Reject; rewrite explicitly as `version: 2` |
| Runtime paths and service names | Use platform-native system roots plus `$HOME/.immortal`; validate ownership |
| PID output files | Preserve as output-only metadata |
| Go `pid.follow` configuration | Reject; use explicit descriptor tracking and lifecycle hooks documented in the [migration guide](INSTALL.md#definition-migration) |
| HTTP-over-Unix-socket control | Replace with a bounded versioned protocol |
| Go status JSON | Preserve equivalent information in `immortalctl --output json` |
| Exact internal Go architecture | Do not preserve |

The [definition migration guide](INSTALL.md#definition-migration) maps the
historical fields to their v2 decisions and explains why numeric PID adoption
cannot preserve the new ownership guarantees. In particular, a PID-file value
does not prove which generation created it and may name an unrelated process
after PID reuse; foreground ownership or an inherited lifetime descriptor does.

`immortalctl` output consumers must account for the explicit discovery scope:
the table begins with `SCOPE`, and JSON records include a `scope` field. This
removes unsafe implicit precedence when system and user services share a name.

Two historical requests are explicit contracts:

- [Issue #71](https://github.com/immortal/immortal/issues/71): support
  retry-until-success with `restart = on-failure`, configurable successful exit
  codes, and optional supervisor exit when no restart is required.
- [Issue #68](https://github.com/immortal/immortal/issues/68): support portable
  readiness and start conditions. OS-specific boot ordering remains the init
  system's responsibility.

## Configuration

The only accepted schema is `version: 2`. The version marker is mandatory,
unknown fields fail validation, commands are argv arrays, durations state their
unit, and every nested policy is typed. `environment` is the canonical
environment-map field; `env` is an accepted input alias, but a document cannot
contain both and canonical output always uses `environment`. Write numbers and
booleans in typed fields without quotes: `start_delay_seconds: "5"` and
`enabled: "true"` are rejected because quoted values are strings. Environment
values and arguments are text and reach the program as they are written, with or
without quotes: `NO`, `010`, and `1.0` stay that. An empty value is written `''`.
The complete
currently implemented shape is:

```yaml
---
version: 2
enabled: true
command: [/usr/local/bin/api, --foreground]
working_directory: /srv/api
environment:
  RUST_LOG: info
environment_mode: inherit # inherit | clear
user: www
start_delay_seconds: 0

restart:
  policy: on-failure       # always | on-failure | never
  success_exit_codes: [0]
  exit_when_done: false
  limits:
    max_retries: null      # restarts after the initial start
    max_elapsed_seconds: null
    burst:                 # null disables the rolling limit
      starts: 5
      window_seconds: 60
  backoff:
    initial_seconds: 1
    max_seconds: 60
    multiplier: 2
    jitter_percent: 20
    reset_after_seconds: 60

readiness:
  mode: immediate         # immediate | notify-fd
  timeout_seconds: 30
requires: [database]
start_condition:
  command: [/usr/bin/test, -e, /var/run/network-ready]
  timeout_seconds: 10
  backoff:
    initial_seconds: 1
    max_seconds: 30
    multiplier: 2
    jitter_percent: 20
post_exit:
  command: [/usr/local/libexec/api-cleanup]
  timeout_seconds: 30

log:
  stdout:
    file: /var/log/api/out.log   # a directory `www` can write to
    age: 1d
    keep: 7
    size: 10MiB
    timestamp: true
  stderr:
    file: /var/log/api/err.log
    age: 1d
    keep: 7
    size: 10MiB
    timestamp: true
logger: [/usr/bin/logger, -t, api]
log_adapter: /usr/local/libexec/custom-immortallog
logger_restart:
  max_retries: null       # restarts after the initial logger start
  backoff:
    initial_seconds: 1
    max_seconds: 60
    multiplier: 2
    jitter_percent: 20
    reset_after_seconds: 60

pid_files:
  supervisor: /var/run/api.supervisor.pid
  main: /var/run/api.pid
process_mode: foreground  # foreground | descriptor-tracking
```

### Defaults and readiness

All shown sections except `version` and `command` have defaults; a hook that is
configured needs its `timeout_seconds`. Absent restart
limits mean retry forever. A service its restart policy does not restart,
under `never` or after a successful exit under `on-failure`, stays down: a
supervisor with a control socket keeps running with the service down until an
operator starts it again. A start, restart, or once requested while the
service is stopping, or its post-exit command still runs, is carried out as soon
as that ends, whatever the restart policy would have done. Once a halt, an exit,
or TERM has begun, the supervisor refuses every other lifecycle request with a
conflict, and it refuses `exit` while the service is stopping. While a
descriptor-tracked service runs its stop or reload command, every request but
`status` is refused with exit `75`. `immortaldir`
treats a service that its policy left down like one an operator stopped and leaves its supervisor in
place, so a changed definition stays pending while the service is down: it is
applied once a scan finds the service running again, or, after the supervisor
is halted, by the new supervisor the next scan launches. `max_retries` counts
the restarts the supervisor makes on its own after a start. A start, restart,
or once an operator asks for while the service is not running, and every
operator restart, begins a fresh budget for all three limits; the published
start and failure totals are kept. Exhausting a restart limit normally leaves
the controlled supervisor in `Failed`; with `exit_when_done: true`, it instead
drains its logging graph and exits with the preserved failure reason and
temporary-failure status. `exit_when_done` applies to supervisors `immortal`
starts. `immortaldir` relaunches an enabled service whose supervisor is gone,
and cannot tell one that finished from one that died, so a job would run again
at every scan. It therefore launches every service as if the field were
`false`: the job runs once, and its supervisor stays with the service down or
failed until an operator starts it again, the definition is removed, or the
host reboots. A burst
value requires both nonzero fields, and start history is retained only while a
burst limit is configured, bounded by its `starts` value.
`success_exit_codes` cannot be empty, and only the exit of a service that started
and, with `notify-fd`, became ready is compared with it. One argument, or one
`NAME=value` of `environment`, may hold at most 131071 bytes, the limit of Linux,
on every platform. All of them together, with the path of
the program, must fit the limit of the system (`getconf ARG_MAX`, and on Linux
never more than 6 MiB); about 600 bytes and twice that path are kept free for
what the system and a script's interpreter line add. A command may have 4096 environment variables, inherited
ones included; `post_exit` needs five of them for its own. With
`environment_mode: clear` a program without a `/` needs a `PATH` in
`environment`. What only matters to a service that runs, as this, its account,
its working directory, and a directory in place of a log or PID file, is not
checked with `enabled: false`, so a service can always be disabled. Lifecycle, readiness, and condition
deadlines are capped at 24 hours; scheduled delay/backoff values are capped at
one year so monotonic deadline construction remains representable. `notify-fd`
publishes `IMMORTAL_READY_FD=3`. The child must write the exact six-byte
`READY\n` token before its configured deadline; fragmented writes are accepted,
while invalid tokens, early EOF, and timeout fail that generation, each with the
last result `readiness-timeout`. A service that exits before it is ready has
failed in the same way, also with status 0. The deadline
counts from the start, including time the service spends stopped by
`immortalctl signal stop`: a service paused past its readiness timeout has
failed readiness, and when it continues it is stopped and restarted as its
restart policy says. Pausing never ends the supervisor. The broker
creates the CLOEXEC descriptor channel before spawning, maps only the child
endpoint, and monitors the supervisor endpoint asynchronously without creating
worker threads.

A stop sends `SIGTERM` to the process group and, if the service has not ended
after 5 seconds, `SIGKILL`. The time is fixed. A service that needs longer to
end cleanly, such as a database, needs descriptor tracking with its own stop
command and `timeout_seconds`. Only `SIGTERM` and `SIGINT` make the supervisor
stop its service this way. One that arrives while `exit` is being carried out
comes too late: the service is left running, as `exit` was asked to. `SIGHUP` and `SIGQUIT` end the supervisor at once,
and its process broker then kills the service.

### Example service

The repository includes a minimal portable definition at
[`examples/services/sleep.yml`](examples/services/sleep.yml). Validate it with
`immortal --config examples/services/sleep.yml --check-config`, or exercise
directory planning without creating runtime state with
`immortaldir --once --dry-run examples/services`.
For an interactive run in the development container, start the controlled example in one terminal and
inspect or halt it from another:

```sh
scripts/dev-ssh examples/run-immortal.sh
scripts/dev-ssh examples/run-immortal.sh --daemon
scripts/dev-ssh examples/run-immortalctl.sh
scripts/dev-ssh examples/run-immortalctl.sh halt sleep
```

The start helper relies on `immortal` to create the owner-only
`$HOME/.immortal` root and derive `sleep` from `sleep.yml`. It runs in the
foreground by default; `--daemon` omits `-f` to exercise checked double-fork
daemonization. The control helper shows JSON status, owner and process
identifiers, the supervisor tree, and every member of the service process group
when called without arguments; supplied arguments are forwarded to
`immortalctl`. Both helpers accept `IMMORTAL_EXAMPLE_RUNTIME_DIR` and
`IMMORTAL_EXAMPLE_SERVICE`; setting either makes the start helper use an exact
control directory. The start helper also accepts `IMMORTAL_EXAMPLE_CONFIG`.

### Hooks and conditions

`start_condition` runs before a generation is allocated and has its own retry
history, so a failing dependency check cannot consume service restart limits.
`post_exit` runs after the service generation has ended and before the
selected restart, Down, Failed, or Exited transition is published. Its resolved
service environment also contains `IMMORTAL_EXIT_KIND` (`exit`, `signal`,
`lifetime`, or `lifetime-failed`),
`IMMORTAL_EXIT_STATUS`, `IMMORTAL_GENERATION`, `IMMORTAL_START_FAILED`, and
`IMMORTAL_READINESS_FAILED`. Hook exec failure or a nonzero hook result does not
replace the service result; timeout or supervisor shutdown kills and reaps the
hook process group.

`start_condition` executes through the same single-threaded process broker with
the service's resolved environment, working directory, and credentials. Exit
status zero permits one service generation; nonzero exit, signal termination,
or spawn failure retries with the condition's independent backoff. A timeout
kills and reaps the condition process group before retrying. Condition attempts
never consume service restart limits or increment the service start count.

### Descriptor tracking

Self-daemonizing software which cannot run in the foreground must instead use
the explicit descriptor contract:

```yaml
---
version: 2
command: [/usr/local/sbin/legacy-daemon]
process_mode: descriptor-tracking
descriptor_tracking:
  stop:
    command: [/usr/local/sbin/legacy-daemonctl, stop]
    timeout_seconds: 30
  reload:
    command: [/usr/local/sbin/legacy-daemonctl, reload]
    timeout_seconds: 30
  lifetime_timeout_seconds: 30
```

Descriptor tracking requires both bounded lifecycle hooks. The broker maps only
the service endpoint to descriptor 4 and publishes `IMMORTAL_LIFETIME_FD=4`.
The application must keep that descriptor open across its own fork and close it
only when the self-daemonized generation has ended; writing data is a protocol
failure. The direct launcher PID is cleared as soon as it is reaped, while the
generation remains Ready until EOF. The end of such a service does not show how
it ended, so it never counts as a success: with `on-failure` it is started again,
and a limit it reaches is a failure. Use `never` for one that may simply finish.
`stop`, `restart`, and `halt` execute the
stop hook and then wait `lifetime_timeout_seconds` for EOF. HUP executes the
reload hook. Other raw signals and supervisor detachment are rejected because
there is no adopted PID to target. Hook failure or timeout restores the live
generation instead of pretending it stopped. An operator is told so and may ask
again; after TERM or INT the supervisor itself runs the hook again every 5
seconds until the service has ended, and meanwhile reports `desired` as `halt`
and refuses every other change. If the supervisor connection is
lost, the pre-runtime broker owns one materialized fallback copy of the stop
contract, executes it, and waits for lifetime closure before exiting; group
members still exiting after closure get up to 3 seconds to drain before cleanup
fails. While the generation is live, its group guard's helper reserves the
service's process-group ID even after the launcher is reaped. Broker shutdown
sends `SIGTERM` through that helper to the members still in the group and
`SIGKILL` after a 2-second grace. Helper loss fails delivery rather than risking
a direct signal to a reused group ID. A daemon that called `setsid` has left
the group and is beyond that signal, so shutdown also waits for the lifetime
descriptor to close and the group to empty, and reports a failed shutdown
(exit 70) if either persists. Members that closed the descriptor early and
outlive the generation's completion are awaited, never signalled. The
generation then stays owned, so supervisor-loss cleanup still runs the stop
command.

Foreground mode remains preferred because it preserves direct parentage and
process-group control. Common upstream-supported forms include:

- nginx: `nginx -g 'daemon off;'`; keep `master_process` enabled. See the
  [nginx daemon directive](https://nginx.org/en/docs/ngx_core_module.html#daemon)
  and [command-line switches](https://nginx.org/en/docs/switches.html).
- OpenSSH: `sshd -D -e` keeps the server attached and sends diagnostics to
  stderr. See the [OpenBSD sshd manual](https://man.openbsd.org/sshd.8).
- Redis: configure `daemonize no`, as recommended for external supervisors in
  the [Redis administration guide](https://redis.io/docs/latest/operate/oss_and_stack/management/admin/).

Descriptor tracking is a compatibility boundary for software without a usable
foreground mode, not the default supervision model.

### Paths and environment

When reading a file, Immortal resolves working directories, PID/log paths,
hook/logger executables containing `/`, and service executables containing `/`
before daemonization. File/PID/hook/logger paths are relative to the definition
directory; the service executable is relative to its resolved working
directory. Bare executable names remain unresolved for the process executor's
`PATH` lookup. Without `working_directory` the service keeps the directory
`immortal` was started in under `-f`, and runs in `/` otherwise, so set it for a
command with relative arguments such as `python app.py`.
`environment_mode: inherit` defines overrides after the
supervisor environment; `clear` defines an empty base with only configured
values. Environment map values are passed on exactly as written, so `010`, `1.0`,
and `NO` stay what they are; quote an empty value or one YAML would read as
null. Null and structured values are rejected.

Direct commands also accept `-e DIR` or `--env-dir DIR`. The path is resolved
from the invoking working directory and read once before daemonization. Each
regular file contributes its UTF-8 filename as the key and its first UTF-8 line
as the value; CRLF is stripped, a physically empty file contributes nothing,
and an empty first line sets an empty value. Symlinks and non-regular entries
are not followed and contribute nothing. The real directory and each regular
file must remain stable and readable for the complete snapshot.

The scan is limited to 4,096 directory entries, 256 KiB per first line, and
1 MiB across loaded keys and values. Environment-directory values override the
inherited supervisor environment and remain fixed across service restarts.
`--env-dir` is a direct-command option and conflicts with `--config`; definitions
use `environment` or its `env` input alias instead.

### Logging

Local files and centralized forwarding have separate names. The simplest local
configuration combines stdout and stderr:

```yaml
---
log:
  file: /var/log/api.log
  age: 1d
  keep: 7
  size: 10MiB
  timestamp: true
```

Log adapters and the external logger run as the service's `user`, so that user
must be able to write to the directory of the log, both to create the file and
to rotate it. Immortal creates the file but not the directory:

```sh
install -d -m 0755 -o www /var/log/api
```

A log that cannot be opened does not keep the service from being supervised:
the adapter is retried, `immortalctl` shows the logger in `backoff`, and the
service waits once its pipe is full.

Nested routes are strict stream selection. Defining only `log.stderr` logs only
stderr; it never silently redirects stdout. Defining both routes creates
independent files:

```yaml
---
log:
  stdout:
    file: /var/log/api.log
  stderr:
    file: /var/log/api.err
```

One top-level logger argv always receives combined stdout and stderr without
shell parsing:

```yaml
---
logger: [/usr/bin/logger, -t, api]
```

`log` and `logger` may coexist. For a combined file, Immortal runs
`(stdout + stderr) -> immortallog -> logger`. For selected or split files, each
configured file adapter forwards its original bytes into one shared kernel
pipe; any locally unselected stream writes directly to that pipe. Exactly one
external logger process receives both streams. Local timestamping never changes
the forwarded bytes, and relative ordering between concurrent stdout and stderr
writes is unspecified.

The Go implementation performed local fan-out and rotation inside the
supervisor with `multiwriter` and `logrotate`. Rust v2 instead gives each local
file route a separate adapter process. `immortallog` is the default;
`log_adapter` replaces only that local file writer, not the optional external
`logger`.

```mermaid
flowchart LR
    service["Supervised service"] -->|"stdout (fd 1)"| broker["Broker-owned stream routes"]
    service -->|"stderr (fd 2)"| broker
    broker -->|"configured stream(s) via stdin"| adapter["File adapter process(es)<br/>immortallog or log_adapter"]
    adapter -->|"local copy"| files["Live file and rotated archives"]
    adapter -. "original bytes via stdout<br/>(--passthrough)" .-> pipe["Shared kernel pipe"]
    broker -. "streams without a local route" .-> pipe
    pipe -. "combined stream via stdin" .-> logger["Optional external logger"]
```

A combined `log.file` creates one adapter whose standard input receives both
service streams. Split `log.stdout` and `log.stderr` routes create one adapter
per configured file, and each adapter receives only its selected stream. Without
an external `logger`, the adapter only writes its local file. When `logger` is
also configured, Immortal adds `--passthrough`; the adapter must copy every
original input byte to standard output, which feeds the shared logger pipe.

A custom `log_adapter` must implement the `immortallog` write-mode command-line
contract:

```text
ADAPTER [--max-age SECONDS] [--keep COUNT] [--max-bytes BYTES]
        [--max-total-bytes BYTES] [--timestamp] [--passthrough] FILE
```

It must read until standard-input EOF, report write failures with a nonzero
exit status, and preserve the original byte stream on standard output when
`--passthrough` is present, including what it read before a failure.

`--max-total-bytes` caps the combined size of retained archives, evicting the
oldest first. It is an adapter-level control only: the `max_total_bytes`
document field is rejected, because a service definition expresses retention
through `size` and `keep`. Moving this work out of the supervisor removes
an in-supervisor byte-copy and fan-out loop; actual throughput still depends on
the adapter, storage, and downstream logger.

`age` accepts bare seconds or `s`, `m`, `h`, `d`, and `w`. `size` accepts bare
MiB or `B`, `KiB`, `MiB`, and `GiB`. Values must be positive whole numbers.
`age` and `size` are independent rotation triggers, checked when output arrives.
`age` measures the live file from when it was created, so restarting an adapter
does not reset the clock and an `age`-only policy still rotates a continuously
written file. Setting the system clock neither delays nor hurries that rotation while the
adapter runs; a file which an adapter finds to come from further in the future than
`age` is rotated at its next write. If the platform cannot report a creation time, an existing file is
rotated once on the next write and its replacement carries an exact clock.
Retention is idempotent: an archive another process already removed does not
fail the write which triggered the sweep.

Files are divided between lines, and a line no longer than `size` is never
split. A longer one may share a file with the lines before it, and is split only
once the file is 64 KiB, or a whole `size` if that is more, past its limit, or
once the line itself has 64 KiB and the file is older than `age`. A failed rotation
never stops output: the adapter keeps writing to the current file, adds one
`immortallog: log rotation failed and will be retried` line to it, and tries
again after 30 seconds. When only the cleanup after a rotation failed, such as
removing an old archive, the line says so, in one file until a cleanup works
again, the other archives are still removed, and the next rotation is not
delayed. On a full disk the adapter keeps what it could not
write and tries again twice a second, so the pipe holds the service back and no
line is lost. If there is no space after one minute it exits with `74`, which
`immortalctl` shows, and is started again; each such exit loses what it had
read, at most 64 KiB. A file that another program renames, removes, or
truncates is noticed at the next write, which opens the path again. If the file
was removed and its path cannot be opened, as when its directory is gone or a
directory took its name, output waits as on a full disk, because nothing would
keep it. Every new
file takes over the mode of the one it follows, and its owner and group where
the adapter may set them, so a log created as `0640` stays private; if the group
cannot be kept, it gets no more access than everyone. Only a regular file is
accepted: a FIFO or device is refused. A symbolic
link is followed when the log is opened: the file it names is rotated, beside
itself, and the link stays. Pointing the link elsewhere later takes effect when
the logger next starts. Each destination belongs to one service; give two services two files.
`log.stdout` and `log.stderr` must differ from each other and from the PID files,
also when a symbolic link leads from one to the other, and the name of a file that rotates
may have at most 200 bytes, so that its archive names stay valid.
`keep` counts rotated archives; the live file is additional. When a trigger is
present and `keep` is omitted, seven archives are retained. `keep` without a
trigger is rejected. `num` remains a deprecated input alias for `keep`, and a
top-level `stderr` remains a deprecated input alias for `log.stderr`;
`--check-config` emits only canonical names and explicit units.

Rotated files use this sibling namespace:

```text
<live-file>.@<unix-nanoseconds>.<immortallog-pid>.<sequence>
```

For example, `/var/log/api.log.@1784103427741753038.297839.1` records the
rotation instant, the adapter which performed it, and a per-adapter collision
sequence. The `@` is a compact rotation marker inspired by multilog; the value
remains Unix time, not TAI64N, and Immortal does not claim multilog's `.s` or
`.u` processing states.

Inspect one live-file namespace in chronological order without requiring the
live file itself to exist:

```sh
immortallog archives /var/log/api.log
immortallog archives --output json /var/log/api.log
```

The default space-aligned table places the path first, followed by readable
UTC, bytes, and adapter PID; numeric columns are right-aligned. Sequence remains
available in the path and as a structured JSON field. JSON also preserves the
exact Unix-nanosecond identity as a string. Both forms ignore malformed names,
directories, symbolic links, unrelated files, and the earlier prototype
`.immortal-archive.` names.
`archives` is reserved as the first positional token; write a relative live
file with that literal name as `./archives`.

Logging routes are broker-owned process graphs, not in-supervisor byte
multiwriters. `immortallog --passthrough` writes the original unbounded stream
downstream while rotating its local copy. The broker creates stable CLOEXEC
pipes before starting processes, starts the shared logger before file adapters,
and gates the first service start on every required process. Restarts receive
duplicated endpoints, preserving pipe identity, buffered bytes, and lossless
kernel backpressure. `logger_restart` controls only the one external logger;
file adapters remain independently supervised. On shutdown, adapters drain
first, their final descriptor closes the shared pipe, and the external logger
then drains before bounded TERM/KILL escalation.

Logger exhaustion before a service generation exists cancels childless
pre-start work and publishes `Failed`. Exhaustion while a service is live leaves
the service running and reports failed logger health. An accepted `start`,
`once`, or `restart` resets the logger retry history and retries a waiting logger
at once. A logged service
currently rejects control `Exit`, because abandoning only the service would
break ownership of its logging graph; use `Halt` until whole-graph detach is
implemented. So does a running service that `immortaldir` manages, also while
`immortaldir` itself is stopped: with its supervisor gone, it would be started a
second time.

The resilience contracts execute a non-executable logger target, stream 16 MiB
through a deliberately paused logger, and run a logger which consumes EOF but
survives TERM. They prove that permission denial prevents the service start,
kernel-pipe backpressure remains lossless, and drain expiry escalates through
TERM to KILL before the broker is reaped. At shutdown a logger that waits to be
retried gets one last start, because its pipe may still hold output; one that has
failed, or fails that start, counts as down, so shutdown does not spend grace
periods waiting for a process that does not exist. Output that no logger has read by
then is lost, unless a process the logger left behind still reads it. Its size is written to the supervisor's standard error:
`logging ended with N bytes of output that the logger had not read`. A daemonized
supervisor has no such stream; `status` shows a logger that gave up, but not one
that runs without reading.

### Direct commands and precedence

Exactly one service source is accepted. With `--config`, direct service-policy
options are rejected instead of overriding or silently merging with definition
fields; change the definition directly. The launch-only `-f`/`--foreground` and
`--control-dir` options remain valid with either source. `--managed` is what
`immortaldir` adds to the definitions it launches, and is not meant for operators:
it needs `--config` and `--control-dir`, excludes `--foreground`, and lets
`immortaldir` stop the service when its definition is disabled. `-n`/`--name` is
direct-command-only and conflicts with both `--config` and `--control-dir`.
`--check-config` validates and emits the same canonical schema without creating
runtime state or modifying the input. Without `--config`, either a service name
or an exact control directory is required; CLI defaults are then resolved first
and explicit CLI values override only those defaults. Place every Immortal
option before the child command. Arguments after the command begins are always
child argv, even when they look like Immortal flags.

Direct commands accept `-l FILE`/`--logfile FILE`, which combines both streams
and preserves the Go defaults of 1 MiB rotation with seven archives. They also
accept one exact external logger argv; `--` separates it from the service argv:

```sh
immortal -n api --logfile /var/log/api.log \
  --logger /usr/bin/logger -t api \
  -- /usr/local/bin/api --foreground
```

The two logging options may coexist and both conflict with `--config`. The
historical `--log-file` spelling remains rejected, as does single-dash
`-logger`, which could otherwise be misread as `-l ogger`. The historical
`-name` form becomes `-n`/`--name`; the exact `-name` token is rejected so it
cannot be misread as attached short value `-n ame`. The historical foreground
shorthand `-n` becomes `-f`/`--foreground`. `--follow-pid` remains unsupported;
use foreground execution or descriptor tracking because runtime identity never
comes from a PID file or transient process identifier.

`-w SECONDS`/`--wait SECONDS` delays only the first start and sets the same
`start_delay_seconds` field a definition would, so it shares the one-year
scheduling cap above. A larger value is rejected as usage before any runtime
state is created. Every direct option is materialized into one definition which
is then validated exactly like a parsed file, so an invalid `--retries`,
`--user`, `--working-dir`, `--logfile`, `--logger`, or pid-file path fails
before process setup rather than during supervision.

## Runtime and control

The system runtime root is `/run/immortal` on Linux, `/var/run/immortal` on
FreeBSD, and `/private/var/db/immortal/run` on macOS. Linux and FreeBSD use their
native ephemeral location for transient Unix sockets. launchd has no pre-start
hook to recreate an ephemeral root, so macOS uses a persistent one which the
installer creates once. The portable user root is
`$HOME/.immortal`. `immortaldir` defaults to the platform system root.
`immortalctl` automatically discovers both roots, while `--runtime-scope
system|user` narrows automatic discovery and an explicit `--runtime-dir` or
`IMMORTAL_SDIR` selects exactly one custom root. A `--runtime-scope` on the
command line outranks `IMMORTAL_SDIR`.
[FHS `/run`](https://specifications.freedesktop.org/fhs/latest/run.html)

The Linux and FreeBSD system runtime roots are ephemeral state and must be
recreated by the platform service manager after boot; the shipped systemd unit
does this with `ExecStartPre`. Use canonical `/run/immortal` on Linux rather
than its commonly symlinked `/var/run` alias, and `/var/run/immortal` on
FreeBSD. The macOS root persists instead, so it is created once at install
time. An ordinary config or named direct launch instead creates
`$HOME/.immortal` with mode `0700` when absent. Existing automatic user roots
must be real directories owned by the effective UID with exactly that mode.
Immortal resolves an existing home-directory alias such as
`/home -> /var/home`, provided the resolved home belongs to the effective UID
and is not group/world writable; the `.immortal` entry itself may not be a
symlink. A `HOME` that belongs to another user, which plain `sudo` keeps on
macOS, is not used: the effective user's home then comes from the account
database. `--control-dir` is exact and does not create or reinterpret its parent
root.

A running supervisor needs its `ROOT/SERVICE` directory: through it
`immortalctl` and `immortaldir` find it, and its lock there keeps a second copy
away. When the directory or anything above it is removed or moved, the
supervisor notices within about two seconds, stops its service as `SIGTERM`
would, and exits `75`. A directory that is back within a second costs nothing; a
symbolic link to its new place does not count, because clients refuse it. When
only the directory of one service is gone, a running `immortaldir` starts that
service again at its next scan. When the whole root is gone, it exits `75` at its
next scan, and starts every enabled service again once its init system has
restarted it; on macOS an operator has to create the root again first. A new copy
can run beside the old one while the old one is still stopping. A service started
by hand stays down. A lock that cannot be looked up for another reason, such as a
permission, only causes a report. Do not remove the directory to stop services;
use `immortalctl halt --all`.

Without an exact control directory, `run.yml` selects service `run`, while
`immortal -n sleeper sleep 30` selects service `sleeper`. Names contain 1-255
ASCII bytes drawn from letters, digits, `_`, `-`, or `.`, may not begin with
`.`, and are never silently sanitized. The complete
`ROOT/SERVICE/immortal.sock` pathname may not exceed the portable 103-byte Unix
socket limit, and this is checked before creating runtime artifacts. An unsafe
configuration filename stem is rejected; a direct command without `--name` is
a usage error.

Each service is discovered only at `ROOT/SERVICE/immortal.sock`. The root must
be absolute, canonical, a real directory, and not group/world writable. The
automatic user root has the stricter ownership and mode contract above. Service
directories must grant no group/other bits (normally `0700`); sockets must be
mode `0600`; root, service directory, and socket ownership must agree. Hidden,
unsafe, symlinked, wrongly owned, or wrongly typed entries are reported and
ignored without mutation. A service directory without a socket is what a halted
supervisor leaves behind and is passed over silently.

Automatic discovery has one global 4096-service bound. A missing automatic root
is treated as empty; an unsafe automatic root is isolated, reported, and makes
the overall result partial without hiding valid services from the other root.
Failure to resolve an optional user home is isolated in the same way, so system
discovery still proceeds. An account whose home does not exist simply has no
user services.
Status output includes `system`, `user`, or `custom` scope. Identical names from
both automatic roots remain visible for all-status output, but a command that
names the service, `status` included, is rejected as ambiguous until `--runtime-scope` selects one root.

The server authorizes only root or the socket owner using native Unix peer
credentials on Linux, macOS, and FreeBSD. An unauthorized peer is answered with
a `permission-denied` response and disconnected, so clients exit `77` rather
than reporting an ambiguous transport failure. It never removes an entry merely
because it looks stale, and listener cleanup removes only the exact socket
device/inode it created. Frames are limited to 64 KiB, reads/writes/connects and
accepts have five-second idle deadlines, except that a client awaits the reply
to a mutation for its lifecycle deadline, and active clients are bounded. Every
mutation is preceded by a status probe and carries the process ID of the
supervisor that answered it and `NoChild` or an exact generation. Unguarded
mutations, generation races, and a supervisor that has meanwhile taken the place
of the one meant are rejected.

Status responses use a typed bounded binary payload rather than an
interpolated string or privileged JSON parser. The payload carries supervisor
and main PID, desired and observed state, readiness, uptime/down time, start and
failure counters, last result, backoff, logger health, and argv, which is exact up to 1024 arguments and
32 KiB. Beyond that it is cut, and ends with `…` and a checksum of the whole argv. When a
start fails before the program runs, the payload also carries the stage of
process creation that failed, how it failed, and the operating-system error;
while a logger stage is not healthy it carries that logger's most recent
failure in the same form, or its exit status or terminating signal. Both are
fixed-size typed values, never free text. `completed` in JSON is `true` when
the service ended successfully and its restart policy, or `once`, left it down;
a service an operator stopped is never completed, even if it exited with the
same status. `ownership` in JSON tells who decides about the service:
`operator` when the supervisor was started by hand, `manager` when `immortaldir`
launched it, `disabled` once it was asked to stop because its definition is
disabled, and `released` when somebody asked for a start after that. Whether the
service runs is in `state`. Command
argument count, individual argument length, and total frame size are bounded.
`immortalctl` alone converts this payload to stable JSON or a
control-character-safe table. A failed start is shown as
`spawn-failed:STAGE:CLASS[:ERRNO]` in `LAST` (`last_result` in JSON), for
example `spawn-failed:execute:os-error:2`; a logger failure is shown in
`LOGGER_LAST` (`logger_last_result`) as the same value, `exit:CODE`, or
`signal:NUMBER`; and `MESSAGE` repeats either in words, such as
`logger: execution failed: No such file or directory (os error 2)`. This is
where a daemonized supervisor reports why a service or its logger is not
running. `immortaldir` appends the same cause to `lifecycle deadline
exceeded` when a start it waits for is blocked by one at that moment: a
failed start or logger while no service process exists, or
`service has not declared readiness` once the program runs. A failure which
a later start replaced is history and is not named. The foreground controlled executor populates the
payload from live broker and lifecycle observations, including supervisor/main
PID, argv, starts, failures, timing, backoff, and the last terminal result.
After the authenticated socket is bound, status reports `Initializing` while
required logger stages are starting or backing off; no service generation or
main PID exists in that state. Successful logger initialization transitions
exactly once into normal start processing. Bounded logger exhaustion instead
publishes `Failed`, and an explicit start operation can retry initialization.
Halt, `SIGTERM`, and `SIGINT` end an initializing supervisor cleanly, and stop
takes it to `down`: the loggers are still retried, but the service is not
started when they recover. A start requested meanwhile waits for them.
The authenticated socket loop isolates each client, forwards requests through
a bounded channel, and waits for the single-owner supervisor event loop to
publish the completion response. Socket tasks never mutate lifecycle state.
At shutdown the server stops accepting; a connection whose response is
already queued still writes it, every other one ends at once, and all
connection tasks are joined.

Lifecycle mutations wait up to `--timeout 30` seconds by default. Start waits
for Ready, stop for Down, restart for a different Ready generation, and once
for a generation to appear and then return Down. A job may start and end
between two polls; the start counter shows that it ran, which completes a
start, restart, or once as well, also under `policy: always` when the job exited
with status 0. Starting a paused service ends at once with the advice how to
continue it. If the supervisor settles in `failed` or
`exited`, or the service is down because its program could not be executed or
did not become ready, the goal can no longer be reached, so the client stops
waiting and reports an `unavailable` failure with that last status instead of
running out the deadline and reporting a retryable one. An operation that is
still under way at the deadline has the result `timeout` and shows the last
status, with the cause of a failed start. So has one that was never answered,
unless one last look shows its goal reached; its message does not say that the
request was accepted, because nobody knows. Neither settled state
runs a child, so a stop goal is treated as reached. Halt/exit complete when
the control socket disappears, or another supervisor answers there, as for a
service that `immortaldir` starts again, and the supervisor that was asked has
also released its lock. So one whose runtime directory was moved away meanwhile
is not reported as ended before it is. A descriptor-tracked service answers
stop, restart, halt, and reload only after its hook and lifetime wait, so the
reply to a mutation is awaited for the same `--timeout`, and never for less
than five seconds; the wait that follows gets what is left of it, and at least
one second. The status probe before a mutation has five seconds of its own, so
one service takes at most `--timeout` and six seconds more, with a `--timeout` of
at least five. `--no-wait` returns once that reply arrives. `immortaldir` awaits a
mutation's reply for its fixed lifecycle deadline. The outer deadline bounds
polling and each generation comparison remains race-safe.

`immortalctl` selects output with `--output table|json` and `--color
auto|always|never`, which colors the state and the result in the table; `auto`
does so on a terminal unless `NO_COLOR` is set. `--no-header` omits the table header and conflicts with
`--output`. `signal SIGNAL SERVICE` sends a Unix signal, and `--scope
main|group` chooses between the main process and its whole process group.
A successful reply means the kernel accepted the signal, not that the process
acted on it. On macOS, a `stop` that reaches a process while it is inside
`execve` can be dropped, or reported as a stop although the new program keeps
running. `status` then shows `running` for a service that should be stopped,
or `paused` for one that runs, and a later `cont` changes nothing. Sending
`stop` again stops the process for real; `cont` then resumes it and `status`
is accurate again. Termination and user signals such as `term`, `kill`, and
`usr1` are not affected.

A slow machine never ends supervision. The supervisor waits for the process
broker to confirm each start, readiness outcome, and reap; when the broker is
alive but late, because the host is starved, the virtual machine was paused, or
the broker was stopped, the supervisor keeps the service's state, starts no
replacement beside a process whose end it has not seen, and writes
`immortal supervisor: the process broker has not confirmed ... in time; still
waiting` to standard error at most once a minute. A logger start the broker does
not confirm in time is the exception: it counts as a failed logger start, so a
long stall can use up a finite `logger_restart.max_retries`. A daemonized supervisor sends
standard error to `/dev/null`, so the message is visible only in the
foreground or under a service manager that keeps the stream. Nor does a supervisor
wait for a reader: a message that cannot be written there within a quarter of a
second is dropped. Only a broker
that died, or a protocol or ownership violation, ends supervision. A
supervisor told to halt or exit keeps bounded waits so shutdown cannot hang,
and at startup the broker must still report ready within its bound.

`immortaldir` reconciles a definitions directory. `--scan-interval SECONDS`
(default `30`, at most one year) bounds the delay between complete scans, `--max-concurrent-starts
COUNT` (`IMMORTAL_MAX_CONCURRENT_STARTS`) bounds supervisors launched
concurrently within one dependency wave, and `--supervisor-binary PATH`
(`IMMORTAL_BIN`, default `immortal`) selects the executable used to launch new
supervisors. The shipped init units set `--supervisor-binary` explicitly so an
installed prefix does not depend on `PATH`.

`immortalctl` accepts a set of Go-era single-dash spellings, but only when no
subcommand is given, so `immortalctl -t api` still terminates `api`:

| Alias | Equivalent |
|---|---|
| `-1`, `-2` | `signal usr1`, `signal usr2` |
| `-a` | `signal alrm` |
| `-c` | `signal cont` |
| `-i` | `signal int` |
| `-k` | `signal kill` |
| `-in`, `-ou` | `signal ttin`, `signal ttou` |
| `-q` | `signal quit` |
| `-s` | `signal stop` |
| `-t` | `signal term` |
| `-w` | `signal winch` |
| `-A` | `--color=never` |
| `-v` | `--version` |

`-k` targets the whole process group; every other alias targets the main
process. Two aliases in one invocation are rejected rather than resolved by
position.

The Go `-h` alias for `hup` is deliberately **not** accepted. `-h` means help
everywhere else, so honoring it silently signalled a production service
whenever an operator asked for usage. Both `-h` and `--help` display help;
use `immortalctl signal hup SERVICE` to send the signal.

Filesystem notifications use the native recommended backend (inotify,
FSEvents, or kqueue) only as hints. Native FreeBSD builds use inotify on 14.5
and later and kqueue on older releases, so build on the oldest release you
deploy to. Only changes count as hints; opening or reading a definition does
not. Hints are nonrecursive and debounced for 250 ms before a complete scan.
Saturated/coalesced event delivery is safe
because a complete scan runs at startup and at every `--scan-interval`, 30
seconds by default, regardless of notifications. A definitions directory that is removed and created again is
found by that scan and watched from then on, and so is the one a symbolic link above it
leads to after the link was switched to another release. The directory itself must not
be a link. If the new one holds no valid
definition, as when its filesystem is not mounted, the services are left as they are and every scan
says so, also after `immortaldir` was started again. To remove them all, delete
the definitions from the directory itself. To accept the new directory, put any
valid definition into it, which may have `enabled: false`. A continuous `--dry-run`
treats such a directory, or a missing one, the same way.

`immortaldir` can reconcile once or continuously. The definitions directory is
a trust boundary: whoever can write there chooses the command, user, and
working directory of every supervised service, so it must be a real directory
that is not group or world writable and is owned by `root` or the effective
user. A directory failing any of those checks is rejected before the scan, not
reported as a per-file problem. The scan is bounded, and when a directory holds
more definitions than the limit allows, the lexicographically first ones are
kept and the rest are skipped, the first 16 by name and the others as a count; a
service that already runs stays. The surviving set does not depend on directory
enumeration order, so repeated passes agree instead of flapping services. It
creates one dedicated
launcher broker before Tokio, publishes normalized launch snapshots in an
owner-only `.definitions` directory below the runtime root, and starts each
missing supervisor through checked `immortal --config ... --control-dir ...`
daemon startup. Mutations use the authenticated control protocol with exact
generation matching; replacement waits for release of
the supervisor advisory lock. That lock alone says whether a supervisor is
alive: one that was killed leaves its socket behind and is launched again at the
next scan, with its current definition. A held lock without a usable control
socket is reported and retried rather than treated as absence; an unlocked stale
runtime is reclaimed only by the normal checked supervisor acquisition path. Applied
snapshots preserve semantic comparison and enabled/Down intent when
`immortaldir` restarts, and the launch snapshot shows what runs when it ended
between a launch and its record. A supervisor started by hand under the name of
a definition is kept when it runs the same command, and otherwise replaced. Under
a disabled definition it is kept whatever it runs: disabling stops a service that
`immortaldir` started and keeps it from starting by itself, but an operator may run
it. So editing the file does not take down a service that was started by hand, also
when the definition was enabled in between; `immortaldir` then says that it was left
running, and `immortalctl stop` or `halt` ends it. `immortal --config` refuses a
disabled definition, so run a copy that is enabled, with `--control-dir` naming the
service's directory. Enabling the definition replaces such a supervisor. The command is compared when
`immortaldir` first sees the service, so start one by hand only while
`immortaldir` is stopped or the definition is disabled. TERM or INT lets the
change in progress finish and begins no further one: a service whose supervisor
was already halted is launched again first, which can take half a minute, so
give the init system's stop timeout at least 90 seconds, as the shipped units
do. A `--once` pass ended this way exits `75`.

One `immortaldir` at a time manages a runtime root; a second one, also with
`--once`, exits `75`. A record in `.definitions` that is damaged costs no more
than the service it belongs to: it is reported, and a supervisor that runs is
replaced because nothing tells what it runs. When `.definitions` is removed
under a running `immortaldir`, it exits `75` for its init system to start it
again. A service that was being replaced at that moment stays down until then, or,
when the directory only became unreadable, until a scan can use it again. A definition whose name would make the control
socket path too long is reported as invalid. `--dry-run` performs the same bounded scan, change
comparison, and dependency planning without opening a broker or touching
runtime state, so it withholds the start of a service whose requirement is
missing, disabled, or invalid exactly as a real pass does. A dry run plans
from an empty runtime root and assumes each action it lists succeeds; a
continuous one compares every scan with what it has listed so far, so a
withheld start or restart appears in the first later scan in which it is
still needed and its requirement can be met. A `--once` pass,
real or dry, still completes its independent work and then exits `79` when a
service could not be scheduled or applied, and otherwise `78` when it skipped
an invalid definition; each is reported on standard error. The continuous
manager only reports them and keeps running.
`immortal --config FILE --check-config` validates one definition and exits
`78` when it is invalid.

The continuous reconciler retains last-known-good definitions, treats invalid
replacements as present, and requires two complete scans to confirm deletion.
Incomplete enumeration never advances deletion confirmation. A bounded,
owner-only ledger is atomically checkpointed before mutations; applied
snapshots remain configuration authority. This preserves confirmation across
manager restarts and retains a confirmed deletion until the supervisor and its
applied snapshot have both been removed. The reconciler preserves an unchanged
healthy supervisor, stops a service it launched when the definition becomes
disabled, relaunches on re-enable, preserves an operator-requested Down state
across configuration changes, also while that stop is still under way, and says
once that the change waits, and halts a supervisor only after stable
deletion, starting nothing for a definition that is missing meanwhile.
A renamed definition is a deletion and a new service: while the old name still runs, a
start or replacement with the same command is withheld and reported, and made once that
deletion is confirmed, so a rename does not run the service twice. Only an old supervisor that
neither answers nor has a record of its command cannot be recognized. The old name is then stopped even
if the new one cannot start, as when it requires a service that is not ready; do not change
requirements and the name together. An invalid file still counts as present, so one under
the old name keeps its service beside the new one. Replacements are made one after
the other, so two services that exchange a port or a lock need a restart policy that
retries; under `restart: never` the one that found it taken stays down. A disabled service
that an operator starts, through its supervisor or with a new one, stays up until it
is stopped or that supervisor ends. A failed service retains one typed pending mutation for a later scan
without blocking independent services in the current scan. A `requires:` target
which is missing, disabled, or part of a dependency cycle does not stop the
pass: the affected service and everything that transitively requires it are
skipped and reported as isolated failures, every other service still starts,
and pending stops still drain. Dependencies gate initial starts only, so a
service already running when its requirement becomes unavailable is left
alone rather than cascaded down. A requirement is met while the required
service is Ready, and by a job that completed successfully. A Ready job may
still be running; use `start_condition` to wait for its result instead. A start
withheld because its requirement is not ready is reported as a failure of that
service and retried by every later scan. Operational stops
and replacements are made one after the other, and each replaced service is
launched as soon as its own supervisor has ended, so a slow stop keeps no other
service down. An operator's stop of a service that still waits for its turn is
respected. The new launch snapshot is written, and the supervisor binary, the
programs of the definition, its account, and its PID file directories are
checked, before the old supervisor is halted, so a full disk or a missing program
leaves the service running. If the finished snapshot can then not be given its
name, the new supervisor is launched from it all the same, and the failure is
reported. A program counts as there when it is a file that `immortaldir` itself
could execute. Whether the service's account may, or whether a script's interpreter
exists, shows only at its start, after the old supervisor has ended. Should the records beside it not be writable either, the next
`immortaldir` may replace that supervisor once more. Programs are looked up in the `PATH` of
`immortaldir`; `--dry-run` and `--check-config` do not look for them, because
theirs may be another. A change of only `requires` or `exit_when_done`,
which a supervisor never sees, restarts nothing. Independent checked starts run
in bounded batches. A batch waits for every
launch it started, however slow the host is, and writes `reconcile: still
waiting for N supervisor launches` to standard error once a minute meanwhile.
A definition counts as applied as soon as its supervisor launched with it;
`APPLIED` is printed once the service is Ready or a short job has run, and a
service still not Ready 15 seconds after its launch is reported but
keeps running and is not relaunched. A supervisor that ends before that is
reported at once and launched again at the next scan. A start the supervisor has given up, or that an
operator has stopped, is reported at once as `service settled in` its final state, with the cause. `SIGTERM` and `SIGINT` are observed while idle or during
reconciliation; an in-flight mutation, including a slow launch batch, reaches
its safe boundary before `immortaldir` shuts down and reaps its otherwise
childless launcher broker. The independent service supervisors it previously
started remain running.

## Boot and network ordering

The host init system starts and stops `immortaldir`; Immortal does not replace
PID 1 or duplicate machine boot policy. Use coarse OS ordering only to ensure
the definitions/runtime filesystems and basic networking machinery exist, then
use each service's broker-executed `start_condition` for the exact resource it
needs. Interfaces, routes, DNS, remote peers, and credentials can change after
boot, so “the network target ran” is not application readiness.
[`examples/conditions/network-online.yml`](examples/conditions/network-online.yml)
waits for a default route, such as one configured by DHCP, before every start.

- On Linux with systemd, install a normal `Type=simple` unit for
  `immortaldir`. Add both `Wants=network-online.target` and
  `After=network-online.target` only when the directory manager itself needs a
  configured network; `network.target` alone does not mean connectivity is
  usable. See the official
  [systemd network-ordering guidance](https://www.freedesktop.org/software/systemd/man/257/rc-local.service.html).
- On FreeBSD, install an `rc.d` wrapper with `# PROVIDE: immortaldir`, a
  site-appropriate `# REQUIRE:` line such as `NETWORKING SERVERS`, and
  `# KEYWORD: shutdown`, then enable it through `rc.conf`. `rcorder` establishes
  ordering, not proof that a required daemon successfully started; the service
  condition remains authoritative. See FreeBSD's
  [rc.d scripting guide](https://docs.freebsd.org/en/articles/rc-scripting/).
- On macOS, install a system LaunchDaemon whose `ProgramArguments` execute
  `immortaldir`, with `RunAtLoad` and `KeepAlive` for the long-running watcher.
  Do not model a dynamic interface as a permanent dependency; Apple explicitly
  notes that network availability can come and go. See
  [Creating launchd jobs](https://developer.apple.com/library/archive/documentation/MacOSX/Conceptual/BPSystemStartup/Chapters/CreatingLaunchdJobs.html).

## Exit status

Help and version exit with `0`. Every executable uses a shared BSD
`sysexits(3)`-style contract for everything else, including a wrong command line:

| Code | Meaning |
|---:|---|
| 0 | success |
| 64 | wrong command line |
| 65 | malformed data or protocol, or a request that the service does not allow in its state or mode |
| 66 | missing `--config` file or service |
| 69 | unavailable capability or supervisor |
| 70 | internal invariant/software failure |
| 71 | operating-system facility failure |
| 73 | runtime/output creation failure |
| 74 | I/O failure |
| 75 | retryable generation conflict or timeout, a supervisor already runs there, or its runtime directory was removed or moved |
| 77 | permission/peer authorization failure |
| 78 | invalid service/runtime configuration, including an unknown account or executable |
| 79 | partial multi-service failure |

## Implementation and release status

The supported configuration, process lifecycle, control, reconciliation, and
logging surfaces are implemented and mapped to success and failure coverage in
[TRACEABILITY.md](TRACEABILITY.md). This includes the strict v2 schema,
fork-backed service ownership, readiness and hooks, authenticated lifecycle
control, dependency-aware reconciliation, replaceable logging adapters, and
archive inspection.

That coverage establishes the current repository contract; it does not declare
production readiness. Sustained adversarial campaigns, reviewed cross-platform
performance budgets, comparative retained runs, 24-hour platform fault
campaigns, and the seven-day FreeBSD canary remain governed by
[VALIDATION.md](VALIDATION.md) and [RELEASE.md](RELEASE.md).

## Coverage-guided fuzzing

The `fuzz` directory is a separate Cargo workspace so nightly-only libFuzzer
tooling never enters the release dependency graph. Its `config` target exercises
the strict configuration byte parser, while `control` exercises both public
request and response frame decoders. A valid version 2 definition seeds the
configuration target; generated corpus entries and crash artifacts remain local
and outside Git.

Install `cargo-fuzz` and run bounded local checks inside the development
container:

```sh
scripts/dev-ssh cargo install cargo-fuzz --locked
scripts/dev-ssh rustup toolchain install nightly --profile minimal
scripts/dev-ssh cargo +nightly fuzz run config -- -max_total_time=60 -timeout=10 -rss_limit_mb=2048
scripts/dev-ssh cargo +nightly fuzz run control -- -max_total_time=60 -timeout=10 -rss_limit_mb=2048
```

The dedicated GitHub Actions workflow runs both targets for one minute after
relevant pushes and pull requests, and for ten minutes on its weekly schedule.
Every run has per-input, memory, job, and overall campaign bounds so malformed
input cannot consume CI indefinitely.

## Developer diagnostic tools

The [`tools`](tools/README.md) directory is a separate, dependency-free Cargo
workspace for manually exercised workloads. These binaries are checked by
normal CI but remain outside the released product workspace and installation
set. Automated process contracts continue to own their hermetic fixtures.

The first workload, `immortal-log-probe`, emits flushed records to stdout and
stderr on a configurable cadence and can exit with a chosen status after a
deadline. Its process IDs, sequences, and final records make logging, restart,
rotation, and drain behavior easy to inspect:

```sh
scripts/dev-ssh just tools-build
scripts/dev-ssh cargo run --quiet --locked -p immortal -- \
  -f -c tools/log-probe-split.yml
```

The split definition exercises independent stdout/stderr files; the companion
`tools/log-probe-combined.yml` sends both streams through one `log.file`.
The split and combined failure definitions retain seven archives and keep the
failed supervisor available after three retries. The
`log-probe-combined-exit-on-success.yml` definition demonstrates terminal
success, while `log-probe-combined-exit-after-retries.yml` demonstrates terminal
failure after the same retry count. See the tools documentation for the complete
exercises and direct `--logfile`/`--logger` scenarios.

## Performance and release evidence

Run the dependency-free benchmark harnesses inside the development
container:

```sh
scripts/dev-ssh cargo bench -p immortal-core --bench core_contracts
scripts/dev-ssh cargo bench -p immortal-core --bench lifecycle_contracts
```

Local results are diagnostic, not portable thresholds or production evidence.
The retained Linux, macOS, and FreeBSD measurements, acceptance method, pending
budgets, comparative campaigns, and candidate evidence are maintained in
[VALIDATION.md](VALIDATION.md).

## Build and validation

Source installation, init-system examples, migration, and rollback are covered
in [INSTALL.md](INSTALL.md). Maintainers must follow the evidence-based
[release-candidate procedure](RELEASE.md); these documents do not imply current
production readiness.

The repository pins Rust 1.97.0, matching `rust-version`. Hosted validation
covers Ubuntu, macOS, and a FreeBSD VM; a locked FreeBSD cross-check remains the
fast compile gate. Exact candidate revisions, workflow runs, toolchains, and
retained artifacts are recorded in
[VALIDATION.md](VALIDATION.md#current-candidate-evidence).

Run project commands in a validation environment from
[AGENTS.md](AGENTS.md#required-validation). On a dedicated VM with the
[native dependencies](#native-dependencies), run from the repository root:

```sh
just ci
cargo check --workspace --target x86_64-unknown-freebsd --locked
```

Through the development container, run from the host:

```sh
scripts/dev-up
scripts/dev-ssh just ci
scripts/dev-ssh cargo check --workspace --target x86_64-unknown-freebsd --locked
```

Every maintained YAML document starts with `---`. The pinned yamllint policy is
part of `just ci` and the hosted quality job.

For repeated release-candidate exercise, run the complete contract suite between
1 and 100 times. Every process contract retains its own hard deadline and
cleanup guard, so a failing iteration terminates without advancing to the next.
In the development container, prefix the command with `scripts/dev-ssh`:

```sh
just soak 10
```

Process changes require native lifecycle tests on Linux, macOS, and FreeBSD.
Every process test must have a hard timeout and clean up every child and process
group on both success and failure. Dependency changes must pass `cargo audit`
and `cargo deny check`.

### Native dependencies

A dedicated VM needs the tools declared in `mise.toml` and
`rust-toolchain.toml`: the pinned Rust toolchain with clippy, rustfmt, and the
`x86_64-unknown-freebsd` target, `just`, `jq`, `rg`, `shellcheck`, yamllint 1.38.0, `cargo-audit`,
and `cargo-deny`. With mise, run from the repository root:

```sh
mise trust
mise install
```

Without mise, install them manually from the repository root:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none
export PATH="$HOME/.cargo/bin:$HOME/.local/bin:$PATH"
rustup toolchain install
cargo install --locked just ripgrep cargo-audit cargo-deny
pipx install yamllint==1.38.0
```

Install `jq` and `shellcheck` with the system package manager.

`rustup toolchain install` without an argument installs the toolchain,
components, and targets pinned in `rust-toolchain.toml`. Keep `~/.cargo/bin` and
`~/.local/bin` on `PATH` in later shells too. Distribution yamllint packages may lag the pinned
release (Debian 13 ships 1.37.1), so install it with pipx or
`uv tool install yamllint==1.38.0`. Linking also needs a C toolchain (`cc`), and
the resource soak samples processes through `ps`. Debian's default umask 002
leaves the checkout group-writable, and `immortaldir` rightly refuses a
group-writable definitions directory; `scripts/rehearse-upgrade` plans a private
copy, but run direct examples after `chmod go-w examples/services`.

Do not mix the two paths on one host. Once `mise install` has run, its shims
precede `~/.cargo/bin` on `PATH`, including `cargo` and `rustc`, and fail in the
repository while `mise.toml` is untrusted.

## Contributing

Contributions of all kinds are welcome, including carefully supervised
AI-assisted work. The contributor remains responsible for understanding and
reviewing every submitted line. Generated volume is not evidence of progress:
keep changes focused, remove unrelated noise, and include the tests and
documentation needed to justify the behavior.

Before submitting a change:

1. Read the [Contributor and Agent Contract](AGENTS.md) completely. It applies
   equally to human and AI contributors.
2. Read the relevant architecture and safety boundaries in
   [DESIGN.md](DESIGN.md).
3. Confirm the current implementation and its contract coverage before changing
   behavior; roadmap text is not evidence that a feature is absent.
4. Run the complete validation described above, including the FreeBSD target
   check.
5. Keep public CLI, configuration, and control-protocol changes deliberate and
   document their rationale and upgrade impact.

When using an AI coding agent, explicitly direct it to read `AGENTS.md`,
`README.md`, and `DESIGN.md` before editing. Review its diff, test claims, error
paths, and process-cleanup behavior yourself before submitting the work.
