# 1. The fork has versions of its own, and shares the major one with its viewer

**Status:** accepted · **Date:** 2026-12-27

## Context

This fork follows [jetkvm/os-services](https://github.com/jetkvm/os-services) and adds the direct connection, which [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs) shows.
Users install both programs on different computers, and update them at different times.
They have to know which versions work together, and whether an update asks something of them.

- **Upstream's version with a number of ours**, such as 0.4.8-1, says neither: a change of ours that breaks a script looks like one that does not.
- **One version for both programs** would make every fix in one of them an empty release of the other.

## Decision

- **Major: the protocol of the direct connection.** This program and jetkvm-desktop have the same major version, and any two releases with the same one work together.
  It changes only for a change that an older viewer or service cannot take part in, and then in both.
- **Minor: a change that breaks something for users.** That is the command line, a configuration file, or a behaviour or default that they rely on.
- **Patch: every other change**, new features included.

Each program moves its minor and patch versions at its own pace.
A commit that breaks something for users has a `!` in its subject, such as `feat(direct)!: listen at another port`.

The version is in `.bumpversion.toml`, and `bumpversion minor` or `bumpversion patch` commits and tags it.
The tag has no `v`, which upstream's have, and its build reports that version.
`Cargo.toml` keeps the version of upstream that the fork is based on, so a rebase has nothing to settle there.

The viewer refuses a service with another major version and says which of the two to update.
The service sends its version in its first message and compares nothing itself.

## Consequences

- The first release is 0.5.0, above upstream's 0.4.8, so whatever compares the two does not take ours for the older one.
- A later release can have the number of one of upstream's. The `v` tells the tags apart.
- A build without a release reports upstream's version. If upstream moves to 1.0 before this fork does, the viewer refuses such builds.
- The protocol between the service and a KVM has a version of its own, in [PROTOCOL.md](../PROTOCOL.md), which is upstream's.

## References

- `.bumpversion.toml` and `.github/workflows/homebrew.yml`
- `SENDER_VERSION` in `src/protocol/mod.rs`, sent by `src/direct/signaling.rs`
