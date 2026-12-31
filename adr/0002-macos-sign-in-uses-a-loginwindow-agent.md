# 2. macOS starts a separate run of the direct service at the login window

**Status:** accepted · **Date:** 2026-12-30

An administrator can install one `LoginWindow` LaunchAgent for one account. It
runs a copy of the same signed app as the account's `Aqua` agent. `launchd` runs it
as root, and any administrator can replace an app in `/Applications` without a
password, so the installation copies the app to `/Library/PrivilegedHelperTools`,
where only root can write. After an update, the installation is repeated.

The login-window run reads that account's existing key, password, settings and
viewers. Only known viewers can connect, with the password if there is one. They get the screen, keyboard and mouse. The
agent serves the same addresses as the desktop service. `launchd` restarts it
after a failure and stops it at sign-in. The account's `Aqua` agent retries its
listeners until it can bind.
The viewer reconnects using the same key. FileVault has to be unlocked before
macOS can start either run.

While the account stays signed in behind the login window, as after switching users,
its `Aqua` agent keeps the addresses, and the viewer gets no picture. The network has
to be up before sign-in: Tailscale's app for the Mac is not, and `tailscaled` is.

The program has an empty section `__CGPreLoginApp,__cgpreloginapp`. On macOS 26,
the login window gets the keys of a program with the section, and none of the same
program without it. We found no documentation of the section by Apple, so a later
macOS can change this.

At the first capture, macOS asks over the login window whether the app may record
the screen. The viewer can answer with a click on **Allow**.
