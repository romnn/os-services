# Agent instructions

This is a fork of [jetkvm/os-services](https://github.com/jetkvm/os-services). It adds the direct connection for [jetkvm-desktop](https://github.com/romnn/jetkvm-desktop-rs). `main` is rebased onto upstream's, so keep changes to upstream's files small.

[docs/development.md](docs/development.md) says how to build and test. Read the decision records in [adr/](adr/) before you change what they govern. A record says what holds today, so a change that alters a decision rewrites its record or removes it. An agreed design gets its record before the work starts. Ask first when something goes against a record.

The documentation for users is one site for both programs, in `docs/content/docs/` of [jetkvm-desktop-rs](https://github.com/romnn/jetkvm-desktop-rs), and a change here that users notice belongs there too. So `docs/install.md` and `docs/troubleshooting.md` of upstream stay deleted after a rebase: what upstream changed in them goes there, into `behind-jetkvm/`, `run/` and `getting-started/`, or into `help/jetkvm-messages.md`.

# Versions

[ADR 1](adr/0001-versions-of-our-own.md) has the reasons.

- **Major:** the protocol of the direct connection. It is the same as jetkvm-desktop's, and changes only in both.
- **Minor:** a change that breaks something for users: the command line, a configuration file, or a behaviour or default that they rely on. Its commit has a `!`, such as `feat(direct)!: listen at another port`.
- **Patch:** every other change, new features included.

A change that users notice adds a bullet under `## Unreleased` in `CHANGELOG.md`; a breaking one starts with `**Breaking:**`. Each bullet ends with a link to its pull request in this fork, such as `([#218](https://github.com/romnn/os-services/pull/218))`: open the pull request first and add the link with your next push. A change that rewrites a bullet adds its own link after those that are there. The owner bumps the version and pushes the tag. Fetch upstream without its tags, `git fetch --no-tags upstream`, so that they are not pushed along.

# Pull request reviews

- CodeRabbit and Cursor Bugbot review each pull request.
- CodeRabbit writes some findings only in the summary of its review, without a review thread. A count of the unresolved threads does not find them.
- Before you report that no finding is open, read these three places:
  - The review threads. Include a resolved thread in which a bot wrote the last comment.
  - The summary of each review: `gh api --paginate repos/jetkvm/os-services/pulls/<number>/reviews`.
  - The plain comments of the pull request.
- Read the reviews of all commits. A finding from an earlier commit stays open until it is fixed or answered, also when the review of a later commit does not repeat it.
- Fix each finding, or give the reason for no change. A finding without a thread has no place for a reply, so report it to the owner of the pull request.
- A check that passed applies only to the commit that it ran on. After a push, wait until the bots complete their review of the new commit.
