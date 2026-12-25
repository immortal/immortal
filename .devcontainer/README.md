# Development container

One rootless Podman container, managed by [sshpod](https://www.sshpod.com) from
`devcontainer.json`. The host needs only Podman and sshpod: Rust, mise-managed
tools, and the editor live in the container. Check a host with
`sshpod doctor --provider local`.

```sh
scripts/dev-up
scripts/dev-ssh just ci
scripts/dev-ssh
```

`scripts/dev-up` registers the `local` sshpod provider on first use, and creates
or starts the workspace. After changing this directory, `mise.toml`, or
`rust-toolchain.toml`, run `scripts/dev-up --recreate`: it replaces the container
and keeps the checkout and the named cache volumes.

Container builds stay in named volumes, including one over `tools/target`, so they
never mix with builds made on the host.

| Variable | Effect |
|---|---|
| `IMMORTAL_SSHPOD_PROVIDER` | sshpod provider, `local` by default; name an SSH provider to work on another machine |
| `IMMORTAL_SSHPOD_WORKSPACE` | workspace name, `immortal` by default |
| `IMMORTAL_DOTFILES` | chezmoi dotfiles repository applied on creation, or `none` |

When the host has an SSH agent, sshpod relays it for git over SSH; the keys stay
on the host. For a session with the host's git identity, run
`sshpod ssh immortal --provider local --forward-agent --git-identity`.

Stop the workspace with `sshpod down immortal --provider local`, or remove its
container with `sshpod delete immortal --provider local`.
