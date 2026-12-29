# Security policy

## Reporting a vulnerability

Please do not open a public issue. Use
[Report a vulnerability](https://github.com/Zi0MIX/flanager/security/advisories/new)
on the Security tab of this repository; only the maintainer can read it.

Say which version and operating system you used, what an attacker needs (network
access to an agent, a certificate of the fleet, a local account), and how to
reproduce it. Leave out private keys and other secrets.

## Supported versions

Fixes go into a new release. Only the newest one is supported.

## What counts

Agents run with high privileges and are reachable over the network, so these
matter most:

- talking to an agent beyond the TLS handshake without a client certificate of
  its fleet, or posing as another host
- installing anything other than a newer release signed by this project
- ending processes, or installing updates, where the agent's configuration does
  not allow it
- gaining the rights of the agent, its installer or its helpers from an ordinary
  local account
- crashing an agent, or using up its resources, without a certificate

These are known and intended:

- Every client certificate of a fleet can inspect every agent of that fleet,
  including command lines, and restart it. There is no revocation of single
  certificates.
- Whoever holds the project's signing key, or can push to its `main` branch, can
  release an update.
- The packages have no Authenticode or repository signature.
