# The teardown gate runs only on Docker

Status: done (2026-11-25)

`scripts/gateway-teardown.mjs` finds `docker` on the PATH, fakes engine
failures through a `bin/docker` wrapper and tells the gateway to use Docker.
Every other box-backed gate chooses its engine through
`scripts/container-engine.mjs` and runs on Podman too. On a Podman-only
machine the teardown gate cannot run at all, so a change to egress or session
cleanup is checked there only by CI.

That is how 0.0.8's change (a starting gateway replaces its egress instead of
restarting it by ID) reached CI with this gate still asserting the old
behaviour.

## Fix

- Drive the engine through `scripts/container-engine.mjs`, with the fault
  wrapper named after the engine, and cover Podman's keepalive container in
  the cleanup checks.
- Fail `npm run lint` when a script under `scripts/` that drives containers
  looks up `docker` itself instead of using `container-engine.mjs`.

## Fixed

The gate now takes its engine from `scripts/container-engine.mjs` and passes
all 13 cases on rootless Podman, including the crash case that replaces the
egress and its keepalive. `npm run lint` runs `scripts/container-engine-guard.mjs`,
which fails a script under `scripts/` that looks up or spawns `docker` itself.
