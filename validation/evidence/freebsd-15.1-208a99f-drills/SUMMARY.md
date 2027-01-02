# Release drills of candidate 208a99f

Run on 2026-12-26 on a dedicated FreeBSD 15.1 virtual machine, x86_64, with the shipped rc.d scripts.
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

Step 18 also proves that no manager PID file is left. The previous drills on
FreeBSD (`3befcfc`) cut the services off at shutdown; with the `immortal_halt`
script they now stop in order.
