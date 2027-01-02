# Validation and comparative evidence

Immortal is intended to become a focused, portable daemon supervisor for
Linux, macOS, and FreeBSD. It is not an init system and does not compete with
systemd features such as mounts, timers, device management, or Linux cgroup
policy. Claims about correctness, resilience, or performance require the
evidence defined here; checklist completion or a green workflow definition is
not evidence by itself.

## Evidence rules

Every requirement has one stable identifier and one of four states:

- **Proven**: the referenced automated contract and every applicable native job
  pass for the exact commit.
- **Observed**: retained real-host or comparative evidence exists but is not an
  automated release gate.
- **Pending**: the implementation or required evidence is incomplete.
- **Out of scope**: the behavior is deliberately excluded and its operational
  consequence is documented.

An automated contract must state its deadline and cleanup ownership. Manual
evidence must record the commit, platform, kernel, CPU, toolchain, command,
configuration, outcome, and artifact checksum. A rerun which replaces an
earlier artifact is not an independent sample.

## Correctness and resilience matrix

Requirement identifiers are grouped by prefix: COR (correctness), RES
(resilience), and SEC (security).

| ID | Requirement | Evidence | Platforms | State |
|---|---|---|---|---|
| COR-001 | A service generation is identified independently of a reusable PID. | Supervisor, control, and broker generation contracts | All | Proven |
| COR-002 | Stop, restart, and halt clean the owned process group before generation reuse. | Fork-backed process and controlled lifecycle contracts | All | Proven |
| COR-003 | Exec failure is distinct from successful execution and never publishes Ready. | Broker and executor contracts | All | Proven |
| COR-004 | Configuration, control, broker, and status inputs are bounded and fail closed. | Unit mutation corpora, fuzz workflows, and protocol contracts | All | Proven |
| COR-005 | Unexpected broker death cannot create a duplicate replacement or leave a live member in an owned process group. | `broker_death_contract` plus `fork` group-guard contracts | All | Proven |
| COR-006 | Deliberate process-group or session escape is never misrepresented as portable containment. | Documented limitation and `fork` escape fixture | All | Proven |
| COR-007 | An orphaned descendant adopted after process-group or session escape is reaped as hygiene and never becomes a workload event or aborts the broker. | `broker_subreaper_orphan_contract` and `fork` subreaper acquisition | All | Proven |
| COR-008 | Every group the broker kills, owns, or releases drains before the broker exits; armed-group signals are delivered by the helper while it holds the anchor (helper loss fails without direct delivery); unarmed groups are signalled only through a verified unreaped member leader's pin, and any other group is awaited, never signalled; helper exchanges and foreground-reap kills share phase deadlines, preserving the five-second ordered-shutdown signal/settle budget; an unacknowledged foreground kill closes the guard fail-closed rather than disarming it; a group it cannot prove empty fails closed. | `broker_signal_budget_contract` (Linux stopped-helper sweeps, foreground reaps, and a TERM-ignoring sibling after broker exit), `broker_retiring_group_contract`, `broker_lifetime_release_contract`, residual-child checks in `broker_subreaper_orphan_contract` and `broker_supervisor_loss_contract`, and `a_nonleader_membership_snapshot_never_authorizes_direct_group_delivery`, `another_nonleader_membership_snapshot_is_not_a_pin`, `armed_group_signals_never_use_direct_delivery`, `helper_gone_kill_retires_without_direct_delivery`, and the `fork` 0.11.0 helper-mediated signal, stopped-helper/anchor, and group probe contracts | All | Proven |
| COR-009 | Supervisor startup owns waitable children before forking, and broker deadline cleanup never signals after policy or exact-child ownership loss. | `waitable_policy_contract`, fork `waitable_children` and `sigchld_ignored`; fixture ownership/release regression in `fixture_ownership_contract` | Shared production code; preload schedules GNU/Linux only | Proven |
| COR-010 | A slow or vanished group-guard helper never ends the broker, and only the supervisor socket can report a departed supervisor; ownership violations stay fatal. | `guard_release` unit tests, `an_io_failure_outside_the_supervisor_socket_is_not_supervisor_loss`, `broker_supervisor_loss_contract` | All | Proven |
| RES-001 | Supervisor loss makes the broker stop and clean every owned group. | Broker supervisor-loss contract | All | Proven |
| RES-002 | Lost or coalesced child notifications cannot leave an owned zombie. | Delayed reap sweep and native lifecycle contracts | All | Proven |
| RES-003 | Logger failure, backpressure, and shutdown preserve the configured lossless contract. | Logger restart, file-adapter, drain, and foreground contracts | All | Proven |
| RES-004 | Interrupted reconciliation retains last-known-good state and retries independent failures; a slow launch batch is waited for, not abandoned, and a launched definition is not relaunched for being slow to become Ready. | Reconcile unit and operational contracts, launch-batch tests | All | Proven |
| RES-005 | Signal storms, control-client saturation, descriptor exhaustion, and interrupted system calls remain bounded. | `resource_fault_contract`, `resource_soak_contract`, `resource_binary_soak_contract`, bounded control-listener and `fork` EINTR contracts, plus the adversarial resource campaign | All | Proven |
| RES-006 | A broker that is alive but late, because the host is starved or paused, never ends supervision: every wait for its answer is reported and kept, and no replacement starts beside an unconfirmed process. | Executor overdue unit tests, `prove_a_stalled_broker_delays_but_does_not_end_a_restart`, and the CPU-starvation drill | All | Proven |
| SEC-001 | Runtime discovery and control authenticate ownership without following unsafe filesystem entries. | Runtime and control contracts | All | Proven |
| SEC-002 | Dependencies pass audit, license, source, and duplicate-version policy. | `cargo audit` and `cargo deny --all-features check` | All | Proven |

`Proven` describes repository contracts, not production readiness. A candidate
must still pass the real-host gates below for its exact commit. RELEASE.md says
which [later changes](RELEASE.md#the-candidate-and-the-release-commit) that
evidence still covers.

Contract scratch space must survive a host reboot when used for release evidence:
set `TMPDIR` under `/var/tmp`. Fixtures that deliberately need a short root for
Unix-socket length limits use `/var/tmp` directly, including their parent-side
rescue lookup; stderr captures honor `TMPDIR`. No fixture should force writes to
a reboot-volatile `/tmp` regardless of the configured scratch directory.

COR-005 is deliberately bounded by COR-006. A process which creates a new
session or joins another process group has escaped the portable ownership unit;
the project must expose that limitation rather than claiming cgroup- or
subreaper-equivalent containment. COR-007 is the complementary hygiene
guarantee: where the platform provides the role the broker adopts and reaps such
escaped descendants once they are orphaned, so their zombies never leak to init,
but it neither signals nor tracks them as owned work. The released `fork` 0.10.0
crate passes its running, stopped, empty-startup, descriptor-isolation,
subreaper-acquisition, and cleanup contracts on native Linux, macOS, and
FreeBSD, including an explicit session-escape fixture; Linux and FreeBSD acquire
the child-subreaper role while macOS retains init reparenting. The released
`fork` 0.11.0 crate, built from fork commit
`bf240d69e96b6f5f3ee58861307cdbb623f02b07`, passed its native Linux, macOS,
FreeBSD, and musl matrix, coverage, and minor-release API check in
[fork CI run 39908664585](https://github.com/immortal/fork/actions/runs/39908664585).
The combined Immortal candidate passes its broker-death and complete workspace
contracts on the same three native platforms.

COR-008 closes the gap the FreeBSD 24-hour campaign exposed at candidate
`dded7ad`: a member of a group the broker had killed could still be exiting when
ordered shutdown completed, and then reparented to the supervisor. Its contracts
fail on the tree before the retiring set and pass with it. Immortal then locked
the exact crates.io `fork` 0.11.0 release and checksum
`9b8b9dc1312e1668be5ffa350e3c0adc9b501b2eeebb1b31206477240cc96554`; no Git or
local patch overrides the reviewed source. Immortal commit
`07971c002e05f385d69ad6f2c17605639f3a6f36`, locked to that release, passed its
native Linux, macOS, and FreeBSD lifecycle jobs, lint, and FreeBSD compile check
in [Rust CI run 39927145070](https://github.com/immortal/immortal/actions/runs/39927145070),
with audit and dependency policy in
[security run 39927145120](https://github.com/immortal/immortal/actions/runs/39927145120)
and both bounded parser fuzz targets in
[fuzz run 39927145349](https://github.com/immortal/immortal/actions/runs/39927145349).

COR-009 includes the inherited-exec ignored-SIGCHLD regression, a broker exiting
at its cleanup deadline, explicit post-creation policy/collection violations,
and policy-reset failure. The fixture regression also exercises early-return
unwinding with an exited broker and surviving member, and modeled group reuse.
`broker_lifetime_release_contract::failed_completion_releases_delayed_member`
additionally rejects launcher exit 73 before successful completion while delaying
the member's first release poll. Release ownership is installed before startup;
member guards are installed before fallible completion checks. Lifetime, retiring
and supervisor-loss fixtures retain release directories through descendant
collection and recorded-group absence (or retain them on a cleanup timeout), and
shell handshakes have independent 20-second deadlines. This closes the transient
release-marker gap that an already-installed-member-guard test did not exercise.
Linux interposition records/suppresses unsafe deliveries; it does not claim
actual PID recycling. Native macOS/FreeBSD execution of this candidate remains
required; cross-checking alone does not establish that runtime evidence.

RES-005 has deterministic contracts for a bounded stop/continue storm,
descriptor exhaustion before broker creation, active control-client limits,
and interrupted waits. Those contracts pass natively on all three platforms.
Two restart-storm soaks additionally exercise sustained fault load at different
boundaries. `resource_soak_contract` drives a real forked broker through a
bounded spawn, signal, and reap storm while sampling the broker's own resident
memory, open descriptors, and surviving children at rest.
`resource_binary_soak_contract` launches the full `immortal --foreground` binary
against a throwaway restart-always service whose child exits at once, so the
supervisor drives its own continuous fork, exec, and reap storm; it samples the
supervisor process's footprint throughout and then confirms a graceful signal
produces a clean exit with no leftover control socket. Both fail on growth past a
generous absolute tolerance, a retained child, or an unclean teardown, and record
schema-checked resource trends when an `IMMORTAL_SOAK_*` or `IMMORTAL_BINSOAK_*`
override scales them into a long run. Both pass natively on Linux, macOS, and
FreeBSD.

At Immortal commit `43a7a6eaf05838efadb58cfbd6ef73cd6c3756c9` the 24-hour
resource campaign, 12 hours per boundary, passed on the dedicated Linux and
FreeBSD hosts described under the current candidate evidence. Every record
passed with clean cleanup: 65 at-rest broker samples per host, and 167,753
(Linux) and 170,475 (FreeBSD) samples of the supervisor under its restart storm.
The broker never retained a child and held a constant 10 (Linux) or 13 (FreeBSD)
descriptors, while its resident memory stayed between 2,820 and 2,836 KiB and
between 5,216 and 5,220 KiB. The supervisor held exactly its one service child
and a constant 12 or 15 descriptors, while its resident memory stayed between
11,676 and 11,740 KiB and between 11,440 and 11,464 KiB.

At Immortal commit `3befcfc4b01b3c66a18624229795d0e1301e89a6` the same 24-hour
resource campaign passed again on both hosts, and a seven-day run, 84 hours per
boundary, followed on each: the resource week of the FreeBSD canary, and an
additional Linux run that no gate requires. Every record passed with clean
cleanup. On Linux the 24-hour run took 65 at-rest broker samples and 167,782
supervisor samples, and the seven-day run 65 and 1,174,796. The broker never
retained a child and held a constant 10 descriptors, with resident memory
between 2,884 and 2,900 KiB over 24 hours and between 3,076 and 3,096 KiB over
seven days. The supervisor held exactly its one service child and a constant 12
descriptors, with resident memory between 11,700 and 11,764 KiB and between
11,352 and 11,360 KiB. On FreeBSD the 24-hour run took 65 at-rest broker
samples and 170,533 supervisor samples, and the seven-day run 65 and 1,193,627.
The broker never retained a child and held a constant 13 descriptors, with
resident memory between 5,216 and 5,220 KiB over 24 hours and between 5,224
and 5,228 KiB over seven days. The supervisor held exactly its one service
child and a constant 15 descriptors, with resident memory between 11,600 and
11,624 KiB over 24 hours and a constant 12,788 KiB over seven days. RES-005
remained Pending until the same campaign passed on a real macOS host, which the
candidate evidence below records.

### Current candidate evidence

The 0.25.0 candidate is Immortal commit `06adf10d510ef8937cad8419069f0468cedccab5`,
recorded in [`validation/CANDIDATE`](validation/CANDIDATE). The isolated Linux
gate passed `just ci` and the locked FreeBSD cross-check. `CI OK` passed on
[`sandbox`](https://github.com/immortal/immortal/actions/runs/53305875582) and
[`develop`](https://github.com/immortal/immortal/actions/runs/53311413641) at
that SHA. The archive build, verification, and installation jobs passed for
all five targets in the
[sandbox rehearsal](https://github.com/immortal/immortal/actions/runs/53305904267).
The [candidate metadata](validation/evidence/github-06adf10-checks/metadata.txt)
records those run links.

The real-host drills passed on Linux and FreeBSD with the verified rehearsal
archives. The first upgrade attempt applied the live-reinstall procedure to
the earlier Rust development build `912d90e` (`0.1.0`). Its services stayed
ready under their original client, while the candidate client's control
requests failed. The corrected drill restored that build, halted its services
with its own client, then installed and started `06adf10`. Reinstalling the
candidate archive and restarting only its manager preserved both supervisor
and service PIDs. The ordered shutdown, services returning after reboot,
rollback to the previous build, and cleanup all passed. The step records
include both the failed attempt and the completed procedures.
[Linux drill evidence](validation/evidence/linux-6.12.118-06adf10-drills/steps.tsv)
[FreeBSD drill evidence](validation/evidence/freebsd-15.1-06adf10-drills/steps.tsv)

Linux, FreeBSD, and macOS began their first benchmark groups on 2027-01-02
from clean checkouts of the frozen revision. The completed benchmark sets,
24-hour campaigns, and the two FreeBSD canary weeks still need review.

The 2026-07-14 and 2026-07-18 reviews bind the process-containment claims to
exact revisions:

- The signed `fork` 0.9.1 tag resolves to commit
  `08d50bf05cd0a63d1567b4f475eb701ff51a2907`, which passed its complete native
  Linux, macOS, and FreeBSD matrix in
  [`fork` run 29318936207](https://github.com/immortal/fork/actions/runs/29318936207).
- Immortal commit `b1d17997a5fbd782c69b7e4145a92db405bc53ce`, locked to the
  crates.io `fork` 0.9.1 release and checksum, passed its complete native Linux,
  macOS, and FreeBSD matrix, lifecycle benchmarks, version checks, and FreeBSD
  cross-check in
  [Rust CI run 29319666973](https://github.com/immortal/immortal/actions/runs/29319666973).
  Its audit and dependency-policy jobs passed in
  [security run 29319666972](https://github.com/immortal/immortal/actions/runs/29319666972).
  The exact checkpoint passed both bounded parser fuzz targets in
  [run 29320496890](https://github.com/immortal/immortal/actions/runs/29320496890).
- As retained historical regression evidence, an independent amd64 FreeBSD
  15.1-RELEASE-p1 host ran the workspace suite twice at Immortal commit
  `e735120c4fca7686d3f8b758b9e81fe54232ac87`, with clean outcomes in 43 and 42
  seconds. The schema-validated records and SHA-256 manifest are retained in
  [`validation/evidence/freebsd-15.1-e735120`](validation/evidence/freebsd-15.1-e735120).
- The child-subreaper wiring (COR-007, `broker_subreaper_orphan_contract`) locks
  the candidate to the crates.io `fork` 0.10.0 release, checksum
  `aafa2fb0e6b3b0886eb36b909c13a5e3dc9d7e0cf436376e43f095177050c029`. Immortal
  commit `69cfa3c15222872924bfb639a0f5dd7357c53561` passed its complete native
  Linux, macOS, and FreeBSD matrix, lifecycle benchmarks, version checks, and
  FreeBSD cross-check in
  [Rust CI run 29658374195](https://github.com/immortal/immortal/actions/runs/29658374195).
  Its audit and dependency-policy jobs passed in
  [security run 29658374231](https://github.com/immortal/immortal/actions/runs/29658374231),
  and both bounded parser fuzz targets passed in
  [fuzz run 29658374252](https://github.com/immortal/immortal/actions/runs/29658374252).
  The workspace suite runs `broker_subreaper_orphan_contract` on all three native
  platforms, so COR-007 is Proven at that commit.
- An earlier candidate, Immortal commit
  `6e261f815cad5a75ad4c38ad38931bc8a2b5caad`, carries the pre-release
  correctness work: cancellation-safe broker request decoding, validation of
  materialized direct commands, isolation of unresolvable dependencies,
  readiness acceptance for any owned generation, an accept loop which absorbs
  transient failures, broker process-group isolation, a bounded restart
  history, a trusted definitions directory, and permission-denied answers for
  unauthorized control peers. It passed its complete native Linux, macOS, and
  FreeBSD matrix, lifecycle benchmarks, version checks, and FreeBSD cross-check
  in
  [Rust CI run 30938300095](https://github.com/immortal/immortal/actions/runs/30938300095).
  Its audit and dependency-policy jobs passed in
  [security run 30938297498](https://github.com/immortal/immortal/actions/runs/30938297498).
  Both bounded parser fuzz targets passed at the immediately preceding commit
  `9375a5d` in
  [fuzz run 30935891204](https://github.com/immortal/immortal/actions/runs/30935891204);
  the fuzzing workflow is path filtered and the only change since that commit is
  a test cleanup path, which no fuzz target reaches. A clean DevPod run of the
  workspace suite left no child, process group, socket, PID file, runtime
  directory, or temporary definition behind. Rows whose evidence is the
  repository suite are therefore Proven at this commit; every real-host,
  duration, and comparative gate below stays Pending.
- Immortal commit `43a7a6eaf05838efadb58cfbd6ef73cd6c3756c9`, locked to `fork`
  0.11.0 as recorded under COR-008, completed the 24-hour campaign on two
  dedicated 2-vCPU virtual machines, each building with rustc 1.97.0: Debian 13
  with Linux 6.12.113 on x86_64, and FreeBSD 15.1-RELEASE-p5 on amd64. The
  contract-soak component ran the complete workspace suite back to back for 24
  hours, with 703 clean passing samples on Linux and 742 on FreeBSD, and the
  resource campaign recorded under RES-005 followed on each host. The
  schema-validated records, metadata, and SHA-256 manifests are retained in
  [`linux-6.12-43a7a6e-validation`](validation/evidence/linux-6.12-43a7a6e-validation),
  [`linux-6.12-43a7a6e-resource`](validation/evidence/linux-6.12-43a7a6e-resource),
  [`freebsd-15.1-43a7a6e-validation`](validation/evidence/freebsd-15.1-43a7a6e-validation),
  and
  [`freebsd-15.1-43a7a6e-resource`](validation/evidence/freebsd-15.1-43a7a6e-resource).
  The supervisor-boundary records, about 100 MB each, are retained
  xz-compressed; decompressing `binary-results.tsv.xz` restores the exact file
  that its manifest covers. The seven-day FreeBSD canary that followed failed
  at contract-soak sample 262: the `operational_contract` cross-restart poll
  read the deletion tracker while the manager atomically replaced it, and the
  snapshot reader correctly rejected the mid-read replacement. No production
  reader runs beside that writer. The next candidate retries that test-only
  race and adds a regression which fails without the retry, and every
  real-host gate restarts at it.
- Immortal commit `3befcfc4b01b3c66a18624229795d0e1301e89a6`, that next
  candidate, still locked to `fork` 0.11.0, completed the campaigns and the
  canary on the same two dedicated virtual machines and toolchain. The
  24-hour contract soak passed with 675 clean samples on Linux and 711 on
  FreeBSD, followed by the 24-hour resource campaign recorded under RES-005.
  The seven-day FreeBSD canary then passed: 4,980 clean contract-soak samples
  in its first week and the resource week recorded under RES-005 in its second.
  A maintenance reboot of both hosts on 2026-11-06 interrupted the resource
  week and the additional Linux seven-day run after about 13 hours; each was
  restarted from the beginning and ran its full duration, and the interrupted
  attempts produced no records. The records, metadata, and SHA-256 manifests
  are retained in
  [`linux-6.12-3befcfc-validation`](validation/evidence/linux-6.12-3befcfc-validation),
  [`linux-6.12-3befcfc-resource`](validation/evidence/linux-6.12-3befcfc-resource),
  [`linux-6.12-3befcfc-extended-resource`](validation/evidence/linux-6.12-3befcfc-extended-resource),
  with the supervisor-boundary records xz-compressed as before; the seven-day
  ones are about 700 MB each before compression. The FreeBSD records are
  retained in
  [`freebsd-15.1-3befcfc-validation`](validation/evidence/freebsd-15.1-3befcfc-validation),
  [`freebsd-15.1-3befcfc-resource`](validation/evidence/freebsd-15.1-3befcfc-resource),
  [`freebsd-15.1-3befcfc-canary-validation`](validation/evidence/freebsd-15.1-3befcfc-canary-validation), and
  [`freebsd-15.1-3befcfc-canary-resource`](validation/evidence/freebsd-15.1-3befcfc-canary-resource),
  compressed the same way.
- At the same commit the lifecycle benchmarks ran twelve times, six hours
  apart, across four days on each of Linux and FreeBSD and establish the
  regression ceilings recorded under Performance evidence, retained in
  [`linux-6.12-3befcfc-benchmarks`](validation/evidence/linux-6.12-3befcfc-benchmarks)
  and [`freebsd-15.1-3befcfc-benchmarks`](validation/evidence/freebsd-15.1-3befcfc-benchmarks).
  The release drills, install, boot, shutdown, strict-v2 migration, upgrade
  from `43a7a6e`, and rollback to it, passed on Linux under the shipped
  systemd unit and on FreeBSD under the shipped `rc.d` script. Each step is a
  traced script retained with its output in
  [`linux-6.12-3befcfc-drills`](validation/evidence/linux-6.12-3befcfc-drills)
  and [`freebsd-15.1-3befcfc-drills`](validation/evidence/freebsd-15.1-3befcfc-drills),
  whose summaries list the findings. On FreeBSD both services restarted about
  two seconds after the reboot, and the services stopped without an ordered
  shutdown: the `rc.d` script has no equivalent of the Linux companion unit
  yet, and the next candidate designs one. The Linux drills found that `INSTALL.md`
  installed `immortallog` where a supervisor does not look for it, and that it
  overstated what `immortaldir --once --dry-run` validates; commit `1c7fbf2`
  corrects both documents and changes no code.
- Commit `5f0e6de` then updated the build-only `libz-sys` to 1.1.33 for
  RUSTSEC-2026-0418, which had turned the security workflow red. `libz-sys`
  reaches the workspace only through `immortal-core`'s build dependency on
  `built`, so no libz code is linked. Rebuilding the release binaries on the
  Linux host at both lock files showed every compiler invocation unchanged
  apart from crate-ID hashes, except the two that compile `libz-sys` itself,
  and the same set of linked crates, so the evidence above still describes
  that code.
- Immortal commit `912d90e482cd280f76e520e17f31595b0c19df6b`, locked to `fork`
  0.12.0, replaced `2d9785c`, whose round stopped on a flaky test, and
  completed the 24-hour campaigns on three real hosts, each building with
  rustc 1.97.0: a Debian
  13 virtual machine with Linux 6.12.113 on x86_64, a FreeBSD 15.1-RELEASE-p6
  virtual machine on amd64, and an Apple M1 Mac mini running macOS 27.2.1. The
  contract soak ran the complete workspace suite back to back for 24 hours with
  577 clean passing samples on Linux, 601 on FreeBSD, and 526 on macOS. The
  resource campaign recorded under RES-005 followed on each host: 65 broker
  samples and 167,764 supervisor samples on Linux, 65 and 167,983 on FreeBSD,
  and 65 and 168,100 on macOS. The broker never retained a child and held a
  constant 10 descriptors on Linux and 13 on FreeBSD and macOS, with resident
  memory between 2,924 and 2,936 KiB on Linux, 4,888 and 4,892 KiB on FreeBSD,
  and 3,056 and 3,504 KiB on macOS. The supervisor held exactly its one service
  child and a constant 12 descriptors on Linux and 15 on FreeBSD and macOS, with
  resident memory between 11,524 and 11,588 KiB on Linux, 11,380 and 11,420 KiB
  on FreeBSD, and 10,832 and 12,112 KiB on macOS. The records, metadata, and
  SHA-256 manifests are retained in
  [`linux-6.12-912d90e-validation`](validation/evidence/linux-6.12-912d90e-validation),
  [`linux-6.12-912d90e-resource`](validation/evidence/linux-6.12-912d90e-resource),
  [`freebsd-15.1-912d90e-validation`](validation/evidence/freebsd-15.1-912d90e-validation),
  [`freebsd-15.1-912d90e-resource`](validation/evidence/freebsd-15.1-912d90e-resource),
  [`macos-27.2-912d90e-validation`](validation/evidence/macos-27.2-912d90e-validation),
  and
  [`macos-27.2-912d90e-resource`](validation/evidence/macos-27.2-912d90e-resource),
  with the supervisor-boundary records xz-compressed as before.
- The seven-day FreeBSD canary at the same commit ran on two dedicated virtual
  machines. Its contract week passed with 4,200 clean contract-soak samples,
  retained in
  [`freebsd-15.1-912d90e-canary-validation`](validation/evidence/freebsd-15.1-912d90e-canary-validation).
  The resource week ran in two parts on a third, dedicated FreeBSD
  15.1-RELEASE-p6 virtual machine, because unattended Proxmox host reboots cut
  earlier attempts. The attempt begun 2026-11-21 was cut after its broker half,
  whose records are retained in
  [`freebsd-15.1-912d90e-canary-resource-interrupted`](validation/evidence/freebsd-15.1-912d90e-canary-resource-interrupted).
  The attempt begun 2026-11-25 completed its broker half (65 clean at-rest
  samples, never a retained child, a constant 13 descriptors, resident memory
  between 5,088 and 5,092 KiB) before a reboot at 2026-11-30 02:00 UTC cut its
  supervisor half. That half was rerun from the start for the full 84 hours on
  the same machine and toolchain with automatic host reboots disabled, and
  recorded 1,176,947 clean samples: exactly one service child, a constant 15
  descriptors, and resident memory between 12,732 and 12,752 KiB. The records,
  metadata, and SHA-256 manifest are retained in
  [`freebsd-15.1-912d90e-canary-resource`](validation/evidence/freebsd-15.1-912d90e-canary-resource),
  with the supervisor-boundary records xz-compressed as before.
- At the same commit the lifecycle benchmarks ran twelve times, six hours
  apart, across three days on each of Linux, FreeBSD, and macOS, retained in
  [`linux-6.12-912d90e-benchmarks`](validation/evidence/linux-6.12-912d90e-benchmarks),
  [`freebsd-15.1-912d90e-benchmarks`](validation/evidence/freebsd-15.1-912d90e-benchmarks),
  and
  [`macos-27.2-912d90e-benchmarks`](validation/evidence/macos-27.2-912d90e-benchmarks).
  Their maxima stay inside the ceilings accepted below.
- The CPU-starvation drill (RES-006) ran on the dedicated Linux host against the
  release binaries of the same commit. Five real supervisors, each with its own
  restart behavior, were driven through four phases for ten minutes idle, two
  hours with four busy loops per CPU, one hour with the same load and the
  supervisor trees at nice 19, and ten minutes of recovery, while the drill
  kept killing their services. Every kill recovered, 46 per service class when
  idle, 547 under load, 251 at nice 19, and 46 after the load ended. The
  slowest recovery was 1.06 s idle, 1.10 s under load, 1.52 s at nice 19, and
  1.26 s afterward, against a 120 s limit. No supervisor exited, none reported a
  failed service, the restart-forever service kept starting in every phase, and
  no orphan or zombie outlived two samples. Resident memory stayed between 4,992
  and 5,124 KiB and descriptors at 12 or 13 per supervisor. The summary,
  samples, and events are retained in
  [`linux-6.12-912d90e-starvation-drill`](validation/evidence/linux-6.12-912d90e-starvation-drill).
  The executor and broker logic is platform-independent core code whose overdue
  tests run natively on all three platforms; the drill itself was not repeated
  on FreeBSD or macOS at this commit.
- The macOS LaunchDaemon install, boot, and shutdown drill is intentionally not
  required for this candidate: Linux and FreeBSD are the server targets, the
  drill needs administrator access the maintainer cannot grant on the macOS
  host, and the macOS 24-hour campaign and benchmarks above are retained
  without it. Immortal makes no macOS production-readiness claim.

- Immortal commit `ee8aa2023173f24cf3cc532907c9afc13bd3d021`, locked to `fork`
  0.12.1, passed its native Linux, macOS, and FreeBSD lifecycle jobs, lint, and
  FreeBSD compile check in
  [Rust CI run 51853151322](https://github.com/immortal/immortal/actions/runs/51853151322),
  with audit and dependency policy in
  [security run 51853151213](https://github.com/immortal/immortal/actions/runs/51853151213)
  and both bounded parser fuzz targets in
  [fuzz run 51853151197](https://github.com/immortal/immortal/actions/runs/51853151197).
  It updates `tokio`, `notify`, `serde-saphyr`, and other linked dependencies,
  rejects quoted numbers and booleans in typed configuration fields, and stops
  the directory watcher from reacting to its own reads. The `912d90e` campaigns,
  canary, benchmarks, and drills therefore do not describe this code, and none
  of them has been repeated at it.
- The first 0.25.0 candidate was Immortal commit
  `8001796e3ba42d9ec1f1e812f98bbf0421332f82`. A review then found gaps in the
  release checks, not in the programs, so it was withdrawn before the long
  campaigns and a new candidate must repeat what follows. After `ee8aa20`
  its programs change only the macOS system runtime root, which named a path
  through the `/var` symlink and was always refused; the build-time dependency
  `proc-macro2` also moved to 1.0.108. The native lifecycle jobs,
  lint, FreeBSD compile check, audit, dependency policy, and both bounded parser
  fuzz targets passed in
  [Rust CI run 51928531455](https://github.com/immortal/immortal/actions/runs/51928531455);
  its macOS job ran on the second attempt because GitHub had no runner for the
  first. In
  [release rehearsal 51941697375](https://github.com/immortal/immortal/actions/runs/51941697375)
  all five archives were built, verified, installed under the platform's init
  system, upgraded in place to the same version, and removed. On a dedicated
  Linux host, the locked release build, the version output of all four programs,
  `just ci` (478 tests), the FreeBSD cross-check, `scripts/rehearse-upgrade`, and
  ten consecutive runs of the workspace suite (469 tests each) all passed with no
  failure. No process, socket, or file of Immortal's was left after any of them.
  The records are retained in
  [`linux-6.12-8001796-checks`](validation/evidence/linux-6.12-8001796-checks).
  The campaigns, canary, benchmarks, and drills were not run at this commit.
- The earlier 0.25.0 candidate was Immortal commit
  `208a99f7332d734d12f189c5f5af7fe945360fd8`. It has the same
  program sources as `8001796` and stricter release checks. The native lifecycle
  jobs, lint, FreeBSD compile check, audit, dependency policy, and both bounded
  parser fuzz targets passed in
  [Rust CI run 51952874073](https://github.com/immortal/immortal/actions/runs/51952874073).
  In
  [release rehearsal 51952872994](https://github.com/immortal/immortal/actions/runs/51952872994)
  all five archives were built, verified, installed under the platform's init
  system, upgraded in place to the same version, and removed, now also with proof
  that FreeBSD keeps no manager PID file. On a Linux host, the locked release
  build, the version output of all four programs, `just ci` (478 tests), the
  FreeBSD cross-check, `scripts/rehearse-upgrade`, and ten consecutive runs of the
  workspace suite (469 tests each) all passed with no failure, although another
  project's tests ran beside some of them. No process, socket, or file of
  Immortal's was left after any of them. The records are retained in
  [`linux-6.12-208a99f-checks`](validation/evidence/linux-6.12-208a99f-checks).
  The release drills, install, boot, shutdown, strict-v2 migration, upgrade from
  `912d90e`, and rollback to it, passed with the release archives on Linux under
  the shipped systemd units and on FreeBSD under the shipped `rc.d` scripts. On
  both, a restart now stops every service in order before the system goes down.
  The records are retained in
  [`linux-6.12-208a99f-drills`](validation/evidence/linux-6.12-208a99f-drills) and
  [`freebsd-15.1-208a99f-drills`](validation/evidence/freebsd-15.1-208a99f-drills).
- The same candidate completed the 24-hour campaigns and the lifecycle benchmarks
  on two hosts, building with rustc 1.97.0: a Debian 13 virtual machine with Linux
  6.12.118 on x86_64, and an Apple M1 Mac mini running macOS 27.2.1 that other
  applications used at the same time. The contract soak recorded 561 clean samples
  on Linux and 526 on macOS. In the resource campaign, 65 broker samples and
  168,305 supervisor samples on Linux, and 65 and 168,173 on macOS, were all
  clean. The broker never retained a child and held a constant 10 descriptors on
  Linux and 13 on macOS, with resident memory between 3,060 and 3,072 KiB on
  Linux and between 3,024 and 3,328 KiB on macOS. The supervisor held exactly its
  one service child and a constant 12 descriptors on Linux and 15 on macOS, with
  a constant resident memory of 11,736 KiB on Linux and between 11,104 and
  12,352 KiB on macOS. On macOS the broker's memory ended at its maximum, inside
  the tolerance and in the range `912d90e` showed, but it is worth watching. The
  first macOS resource campaign was cut after its clean broker half, when the
  host was powered off, and was repeated in full. The benchmarks are described
  under [Comparative reference set](#comparative-reference-set). The records are
  retained in
  [`linux-6.12-208a99f-validation`](validation/evidence/linux-6.12-208a99f-validation),
  [`linux-6.12-208a99f-resource`](validation/evidence/linux-6.12-208a99f-resource),
  [`macos-27.2-208a99f-validation`](validation/evidence/macos-27.2-208a99f-validation),
  [`macos-27.2-208a99f-resource`](validation/evidence/macos-27.2-208a99f-resource),
  and
  [`macos-27.2-208a99f-resource-interrupted`](validation/evidence/macos-27.2-208a99f-resource-interrupted),
  with host and user names replaced before their manifests were written, and the
  supervisor-boundary records xz-compressed as before. FreeBSD also completed
  both 24-hour campaigns at `208a99f`, with 615 clean workspace samples, 196
  clean broker samples, and 509,193 clean supervisor samples. It retained 12
  lifecycle benchmarks across three days. The FreeBSD contract canary was
  stopped on 2027-01-02 when the new candidate was frozen. Its verified backup
  holds 3,035 clean samples from the interrupted run. The subsequent resource
  week remained pending.

Apart from the campaigns, the canary, and the benchmarks recorded above, this
evidence proves the repository contracts. It does not replace the comparative
runs.

The complete public CLI, strict configuration, control, status, and private
broker field inventory is mapped to its success and failure coverage in
[`TRACEABILITY.md`](TRACEABILITY.md). That audit establishes test ownership; it
does not change any Pending real-host or duration gate in this document.

## Supported platforms

[README.md](README.md#supported-platforms) lists the supported platforms. The
real-host campaigns below run on Linux x86_64, FreeBSD x86_64, and macOS on Apple
silicon. Linux aarch64 has only the native CI lifecycle job, and FreeBSD aarch64
only a build and an install test under emulation in the release workflow, so
claims about soak and long-running resource use cover neither.

## Comparative reference set

The common comparison set is Immortal, runit, daemontools, and s6. systemd is
measured only on Linux. Unsupported platform combinations are recorded as
unsupported; competitors are not locally patched to manufacture parity.

Only common daemon-supervision behavior is timed:

- foreground execution and successful exec acknowledgement;
- readiness where the supervisor provides an equivalent contract;
- crash detection and restart;
- status, signal, stop, restart, and shutdown;
- lossless pipe-based logging;
- one, 100, and 1,000 independently supervised definitions where supported.

Feature review uses **proven**, **missing**, **out of scope**, or
**platform-specific**. It does not assign a winner by counting features.
Portable liveness monitoring, resource limits, synchronous reload completion,
broker-death containment, and high-cardinality operation require explicit
review before any new configuration field is proposed.

## Performance evidence

The existing dependency-free harnesses provide internal configuration, codec,
spawn/reap, and signal/reap measurements. Comparative work must additionally
record:

- idle RSS, CPU, descriptors, and processes per service;
- exec and readiness latency;
- crash-to-ready recovery latency;
- control-operation latency;
- logger throughput, backpressure, and exact byte count;
- reconciliation latency at one, 100, and 1,000 definitions;
- shutdown latency and residual descendants;
- descriptor, process, and memory trends across prolonged restart cycles.

Run competitors in randomized order on the same otherwise idle host. Record at
least 30 independent comparative runs across three days. Internal Immortal
regression ceilings are accepted per platform from at least ten retained
benchmark runs spread across at least three separate days at one commit. An
accepted ceiling is no lower than 125% of the maximum observed across those
runs, and a ceiling accepted on one platform never carries to another. Fewer
runs, a single day, or a mixed set of commits does not establish a ceiling.

At commit `3befcfc4b01b3c66a18624229795d0e1301e89a6` twelve retained runs on
the dedicated Linux host, spread over four days, measured `fork-spawn-wait` at
a median of 577,284 ns and a maximum of 613,087 ns, and
`fork-spawn-signal-wait` at 481,232 ns and 513,530 ns. The accepted Linux
ceilings are 766,359 ns and 641,913 ns, 125% of each maximum. The runs and
their summary are retained in
[`linux-6.12-3befcfc-benchmarks`](validation/evidence/linux-6.12-3befcfc-benchmarks).
Twelve retained runs on the dedicated FreeBSD host over the same four days
measured `fork-spawn-wait` at a median of 580,777 ns and a maximum of
623,255 ns, and `fork-spawn-signal-wait` at 362,895 ns and 396,118 ns. The
accepted FreeBSD ceilings are 779,069 ns and 495,148 ns, 125% of each maximum.
They are retained in
[`freebsd-15.1-3befcfc-benchmarks`](validation/evidence/freebsd-15.1-3befcfc-benchmarks).
At commit `912d90e482cd280f76e520e17f31595b0c19df6b` twelve retained runs on
each host, spread over three days, stayed inside those ceilings: Linux measured
a maximum of 638,031 ns for `fork-spawn-wait` and 535,319 ns for
`fork-spawn-signal-wait`, and FreeBSD 578,482 ns and 378,256 ns. On the macOS
host the same runs measured `fork-spawn-wait` at a median of 2,635,091 ns and a
maximum of 2,807,991 ns, and `fork-spawn-signal-wait` at 1,818,879 ns and
1,980,770 ns. The accepted macOS ceilings are 3,509,989 ns and 2,475,963 ns,
125% of each maximum, retained in
[`macos-27.2-912d90e-benchmarks`](validation/evidence/macos-27.2-912d90e-benchmarks).

At the candidate `208a99f` twelve retained runs per host, spread over three days,
stayed inside the ceilings on macOS, with maxima of 2,830,397 ns for
`fork-spawn-wait` and 2,214,400 ns for `fork-spawn-signal-wait`. On Linux they
exceeded them: medians of 1,032,806 ns and 898,125 ns, and maxima of 1,144,443 ns
and 1,135,451 ns. The Linux host is not the one the ceilings were measured on. To
separate the host from the code, `912d90e` and `208a99f` ran alternately on it,
twelve times each: the medians were 1,034,973 ns and 1,037,336 ns for
`fork-spawn-wait`, and 924,128 ns and 924,260 ns for `fork-spawn-signal-wait`, so
the code did not become slower. The accepted ceilings for this Linux host are
1,430,554 ns and 1,419,314 ns, 125% of each maximum. They replace the Linux
ceilings from `3befcfc`, which described a faster host. The runs are retained in
[`linux-6.12-208a99f-benchmarks`](validation/evidence/linux-6.12-208a99f-benchmarks),
with the comparison in `same-host-912d90e-208a99f.tsv`, and
[`macos-27.2-208a99f-benchmarks`](validation/evidence/macos-27.2-208a99f-benchmarks).

Machine-readable result records are UTF-8 tab-separated rows with this header:

```text
schema_version	commit	platform	kernel	cpu	toolchain	supervisor	supervisor_version	scenario	sample	metric	value	unit	outcome	cleanup
```

Schema version `1` requires every column. Numeric values use base-ten ASCII and
an invariant decimal point when fractional. `outcome` is `pass` or `fail`;
`cleanup` is `clean` or a bounded diagnostic. Raw artifacts are retained with a
SHA-256 manifest. Reviewed summaries link those artifacts rather than copying
selected results into documentation.

## Validation tiers

### Pull requests

Pull requests go into `develop` and need:

- `just ci` on a dedicated VM or in the development container, and the locked FreeBSD cross-check;
- native Linux, macOS, and FreeBSD lifecycle jobs;
- short bounded configuration and control fuzzing;
- security and dependency policy.

### Nightly and manual campaigns

- extended fuzzing and deterministic mutation corpora;
- repeated lifecycle and fault campaigns;
- descriptor, child, runtime-entry, and memory trend collection;
- retained benchmark artifacts with complete metadata.

### Release candidate

A release candidate must pass all existing requirements in `RELEASE.md` plus:

1. a 24-hour fault and soak campaign on real Linux, macOS, and FreeBSD hosts;
2. a seven-day FreeBSD canary after the 24-hour campaigns;
3. zero wrong-target signals, duplicate live generations, owned zombies,
   unmanaged owned groups, corrupt checkpoints, or unbounded waits;
4. exact cleanup of owned descriptors, children, groups, sockets, locks, PID
   files, runtime directories, and temporary definitions;
5. reviewed performance and memory trends without unexplained regression;
6. successful install, boot, shutdown, strict-v2 migration, upgrade, and
   rollback drills.

These campaigns run on maintainer-controlled hosts, not as fake long sleeps in
GitHub Actions. Their scripts may automate collection, but a human must review
the complete evidence before changing a requirement to Proven or Observed.
Collect them natively on the target host or a dedicated VM, not in a container:
the evidence metadata records the running kernel, so a container run reports
its virtual machine's platform rather than the host's.

The repository runner repeatedly executes every workspace contract and emits
schema-checked evidence plus a SHA-256 manifest. It is one input to a real-host
campaign; by itself it does not inject every fault, collect resource trends, or
satisfy the release gate. Run this contract-soak component from a clean
candidate worktree with a report path outside the repository:

```sh
just validation-campaign 86400 /tmp/immortal-validation-24h
```

Use `604800` seconds for the contract-soak component of the FreeBSD canary.
Validate any copied result before review:

```sh
just validation-evidence /tmp/immortal-validation-24h/results.tsv
```

A focused single-supervisor resource soak complements that broad runner. It
divides its duration between two boundaries: the broker soak drives one forked
broker through a sustained restart storm, and the binary soak drives a full
`immortal --foreground` supervisor through a self-driven restart storm. Both
sample the supervised process's own resident memory, descriptors, and children,
so their evidence isolates supervisor resource trends from the compiler and
harness. Run it from a clean candidate worktree with a report path outside the
repository:

```sh
just resource-soak 86400 /tmp/immortal-resource-soak-24h
```

It writes and self-validates schema-checked evidence for both boundaries with a
SHA-256 manifest and fails on any unbounded trend or leftover. Use `604800`
seconds for the FreeBSD canary, and review the retained trend before changing
RES-005.

## Finding priority

- **P0**: ownership, cleanup, authorization, resource-bound, or recovery
  invariant violation. It blocks other feature work and release.
- **P1**: a missing portable supervision primitive which operators cannot
  compose safely outside Immortal. It requires a focused design and contracts.
- **P2**: convenience or observability work without correctness impact.
- **Out of scope**: PID 1, Linux cgroup parity, timers, mounts, device
  management, and general systemd unit compatibility.

No universal “better than systemd, runit, daemontools, or s6” statement follows
from this document. A published comparison must name the category, platform,
workload, versions, commit, and retained evidence which support it.
