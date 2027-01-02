# Releasing

Prepare the version on `sandbox`, fast-forward `develop` to the same commit, and
publish it with `just release`. [RELEASE.md](RELEASE.md) owns the evidence a
commit needs before it may be published; this guide owns the steps.

```text
sandbox: changes, version bump, CI OK
   -> develop: same commit, CI OK, release evidence
      -> just release: build, verify, attest, publish, tag
         -> main: same commit
```

You need Bash, Git, Just, jq, Cargo Edit (`cargo set-version`), an authenticated
GitHub CLI, and a Git signing key GitHub recognizes.

## Prepare and publish

1. [Bring `sandbox` up to date](#tidy-and-update-sandbox) with everything merged
   into `develop`, and squash its commits into tidy ones. Commit the changes there,
   with release notes under `## Unreleased` at the top of `CHANGELOG.md`. From the
   clean branch, run one of:

   ```sh
   just bump         # 0.25.0 -> 0.25.1
   just bump-minor   # 0.25.0 -> 0.26.0
   ```

   The bump works in a temporary worktree. It tests, sets the version, runs
   `cargo update`, dates the changelog, tests again, and makes one signed commit.
   If anything fails, your checkout stays as it was.

2. Push it, and wait for **CI OK** on that commit. It covers every native
   lifecycle job, the FreeBSD check, security, and both fuzz targets.

   ```sh
   candidate=$(git rev-parse HEAD)
   git push origin "${candidate}:refs/heads/sandbox"
   ```

3. Fast-forward `develop` to the same commit, and wait for its own **CI OK**.

   ```sh
   git push origin "${candidate}:refs/heads/develop"
   ```

4. Collect the evidence [RELEASE.md](RELEASE.md) requires for this commit. The
   bump refreshes dependencies, so it comes before the campaigns, never after.
   Record the commit in `validation/CANDIDATE`, and commit the results on top of it.
   Only [documents and evidence](RELEASE.md#the-candidate-and-the-release-commit)
   may change from here on, so keep other new work off `sandbox` and `develop`, on
   a local branch, and merge no pull request until the release is out. Bring the
   final commit to `develop` the same way, through **CI OK** on `sandbox`.

5. Run `just release`. It checks the gate, starts the
   [Release workflow](.github/workflows/release.yml) for that commit, follows it,
   and fast-forwards `main` once it succeeds.

A new version must be the next patch, minor, or major version after the highest
tag. The bump and the workflow both enforce it.

### The first release

The workspace is already at 0.25.0, so skip the bump. Replace the changelog
heading with `## [0.25.0] - YYYY-MM-DD` when you record the evidence, and follow
the steps from 2.
`just release` creates `main`. Make it the default branch afterward: until then
GitHub runs no scheduled workflow from this repository's Rust branches.

## What the workflow does

1. **Guard.** Refuses anything but the expected `develop` commit with a passing
   **CI OK**, only documents and evidence changed since the candidate, an allowed
   version, and release notes.
2. **Archives.** Builds each one natively and runs every binary, which must report
   the version and commit being released.

   | Target | Built on | Compiler |
   |---|---|---|
   | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | AlmaLinux 8, so they need glibc 2.28 or later | Pinned |
   | `x86_64-unknown-freebsd` | FreeBSD 14.5 | Pinned |
   | `aarch64-unknown-freebsd` | FreeBSD 14.5, emulated | FreeBSD package |
   | `aarch64-apple-darwin` | Latest macOS runner | Pinned |

   The pinned compiler is the one in `rust-toolchain.toml`. Rust publishes no
   toolchain for FreeBSD on aarch64, so that archive uses the one FreeBSD
   packages. Each archive names its compiler in `RUSTC`.
3. **Verify.** Requires exactly these archives, checks what is inside, and writes
   `SHA256SUMS`.
4. **Install.** Installs each archive on a clean machine as [INSTALL.md](INSTALL.md)
   describes, starts a service through the platform's init system, restarts it,
   replaces the binaries while it runs, halts it, and checks that nothing is left.
   It upgrades to the same version, so it does not cover moving from an older one.
5. **Publish.** Attests the files, uploads them to a draft, compares the uploaded
   checksums, and publishes the draft. GitHub creates the tag at that moment:
   the plain version, such as `0.25.0`, without a `v`. The files are then downloaded and compared once more.

## Rehearse without publishing

Rehearse the release commit shortly before `just release`: the runner images and
FreeBSD's packaged compiler change over time. Start the workflow on `sandbox`:

```sh
candidate=$(git ls-remote origin refs/heads/sandbox | cut -f1)
gh workflow run release.yml --ref sandbox -f expected_sha="$candidate"
```

It builds, verifies, and installs the archives, and keeps them as a workflow
artifact named `release-files`. The publish job runs only on `develop`, so a
rehearsal makes no attestation, draft, or tag.

`just release-check` tests the scripts themselves against a stand-in for GitHub.

## Tidy and update sandbox

`sandbox` is a workbench. Its history may be rewritten until it reaches `develop`,
which keeps what it receives for good. This puts the work of `sandbox` on top of
everything merged into `develop`, and lets you squash, reword, and reorder it:

```sh
git fetch origin
git switch sandbox
git merge --ff-only origin/sandbox
git rebase --interactive origin/develop
git diff --stat origin/sandbox
git push --force-with-lease=sandbox:origin/sandbox origin sandbox
```

The diff may show only what came from `develop`: tidying changes commits, not
files. The push replaces the old commits of `sandbox`. It is refused when someone
has pushed there since the fetch. Do this before a commit is recorded in
`validation/CANDIDATE`, because evidence counts for that exact commit. The rebased commits are new, so they need their own
**CI OK**. `develop` and `main` are never changed this way.

## Branch and tag rules

[`.github/rulesets.json`](.github/rulesets.json) declares the rules GitHub
enforces. They have no bypass, not even for administrators.

| Applies to | Rules |
|---|---|
| `sandbox` | No deletion |
| `develop`, `main` | No deletion or force push, signed commits, linear history, and **CI OK** already passed on the commit |
| Release tags such as `0.25.0` | Never moved or deleted |

Because **CI OK** must already have passed, GitHub refuses to move `develop` to a
commit that was not tested, on `sandbox` or in a pull request, first. Signed
commits and linear history leave squashing as the way to merge a pull request.

`just rules-check` compares GitHub with the file and changes nothing. After a
reviewed change to the file, a maintainer runs `just rules-apply`. In an emergency,
disable the ruleset in the repository settings, and run `just rules-apply`
afterward to restore it.

## When something fails

- **CI or the guard refused the commit.** Rerun failed jobs for a transient
  failure. A source fix goes through `sandbox` and needs new evidence.
- **A release job failed.** Run `just release` again. It retries the failed jobs of
  the same run, and replaces that run's own unfinished draft.
- **The command stopped, or the push to `main` failed.** Run `just release` again.
  It follows a run under way, and only moves `main` when the run already passed.
- **The version is tagged and the release is wrong.** Leave the tag in place and
  release the next version.
- **A draft from another run is in the way.** Confirm that run has stopped and the
  draft is unpublished, delete the draft, and run `just release` again.

## Verify a download

```sh
sha256sum --check --ignore-missing SHA256SUMS
gh attestation verify immortal-0.25.0-x86_64-unknown-linux-gnu.tar.gz \
  --repo immortal/immortal \
  --signer-workflow immortal/immortal/.github/workflows/release.yml
```
