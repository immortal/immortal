# Security policy

## Report a vulnerability

Please report it privately, not in a public issue:
[open a private report](https://github.com/immortal/immortal/security/advisories/new).
Only you and the maintainers can see it.

Include what you can:

- the output of `immortal --version` and your operating system;
- what an attacker can do, and which access they need first;
- the steps, definition, or command that shows it.

Remove credentials and private data from definitions and logs first.

## What to expect

Immortal is maintained in spare time, so these are goals, not guarantees:

- a first answer within seven days;
- an assessment, and a plan if it is confirmed, within 30 days;
- updates in the private report until it is resolved.

Please keep the details private until a fix is published, or until 90 days after
your report, whichever comes first. If more time is needed, we will ask. You are
credited in the advisory unless you prefer otherwise.

## Which versions get fixes

Only the latest release does, as [VERSIONING.md](VERSIONING.md) explains.

## What counts

Examples of problems to report privately:

- controlling or reading another user's supervisor through its control socket;
- signalling or running a process Immortal does not own;
- running a service with more privileges than its definition asks for;
- crashing or blocking a supervisor from an account that may not control it.

Whoever can write to the definitions directory chooses which commands run and as
which user. That is by design, so protect that directory. A process that
deliberately leaves its process group is also a
[documented limit](VALIDATION.md#correctness-and-resilience-matrix), not a
vulnerability.

## How fixes are published

[RELEASE.md](RELEASE.md#security-releases) has the steps. Each fix comes as a new
release with a
[GitHub security advisory](https://github.com/immortal/immortal/security/advisories)
that names the affected and fixed versions.
