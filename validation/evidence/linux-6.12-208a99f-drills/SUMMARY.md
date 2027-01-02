# Release drills of candidate 208a99f

Run on 2026-12-26 on a dedicated Debian 13 virtual machine, x86_64, with the shipped systemd units.
The candidate is the release archive built by
[rehearsal 51952872994](https://github.com/immortal/immortal/actions/runs/51952872994),
checked against its `SHA256SUMS`. The previous version, `912d90e`, was built from
source on the host. Every step stops at the first failed command, and `NN-name.log`
holds its commands, output, and exit status. `steps/` and `kit/` hold the scripts and
definitions. Host and user names are replaced in the logs.

| Step | What it proves | Result |
|---|---|---|
| 01 | The archive matches its checksum, reports the candidate commit, and the host is clean | pass |
| 02 | Unversioned definitions are refused, converted ones accepted and planned | pass |
| 03 | An invalid definition starts nothing, nor does the service that needs it | pass |
| 10 | `912d90e` installs and both services become ready | pass |
| 12 | The upgrade keeps running services, the new client controls old supervisors, and a full cutover runs the candidate | pass |
| 13 | Services survive a manager stop; halting them leaves no process or socket | pass |
| 14, 15 | At a restart both services stop in order, and the boot brings them back | pass |
| 17 | Rollback restores `912d90e` | pass |
| 18 | Everything is removed and nothing is left | pass |

The first run of step 15 failed on a mistake in the check, not in Immortal: `api`
had started in the same second as the restart request, and the check took that
start for the first event of the shutdown. The log already showed both services
stopping cleanly. The corrected check passed on the same data; the first attempt is
kept as `15-after-boot-attempt1.log`.
