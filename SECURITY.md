# Security policy

## Reporting a vulnerability

Report vulnerabilities privately through GitHub's private vulnerability reporting: the
**Security** tab of this repository, then **Report a vulnerability**. Do not open a public
issue for a security problem.

A report is acknowledged within 7 days. A fix for a confirmed issue is released as a patch
version, and the advisory is published once the release is out.

## Supported versions

Only the latest release receives security fixes.

## Scope

In scope:

- the farm protocol between machines: TLS sessions, pairing codes and PINs, membership;
- what a peer can make another machine run or write, including compile jobs, toolchain
  syncing and upgrades;
- the local daemon socket and its access control;
- the store: integrity of cached outputs, and encryption at rest when it is on;
- the rustc wrapper, the build-script trampoline and the shims that setup installs.

The threat model is in the README, under "Security and the threat model".

Out of scope: a machine an attacker already controls as the same user, and build scripts or
proc macros of crates you choose to build (they run as you, with or without mmrc).
