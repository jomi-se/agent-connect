import { seedCodexMock } from "../deploy/gateway/test/fixtures/seed-codex.mjs";
// Real boxed gateway teardown, without credentials or live model calls.
// Check gateway-owned resources before the driver's bounded fallback cleanup.
import assert from "node:assert/strict";
import { spawn, execFile } from "node:child_process";
import { promisify } from "node:util";
import {
  access,
  chmod,
  copyFile,
  mkdir,
  mkdtemp,
  readFile,
  readdir,
  writeFile,
} from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import WebSocket from "ws";
import { stopFixtureChild } from "./test-fixture-cleanup.mjs";
import { requireBoxImage } from "./test-box-images.mjs";
import { gatewayTestBinary } from "./gateway-test-binary.mjs";
import { engine, engineEnv, ownerIdentity } from "./container-engine.mjs";

const image = requireBoxImage();
const exec = promisify(execFile);
const repo = resolve(import.meta.dirname, "..");
const sourceBinary = await gatewayTestBinary({ repository: repo });
const root = await mkdtemp(join(tmpdir(), "agent-connect-teardown-"));
const suffix = root.split("-").at(-1).toLowerCase();
const binary = join(root, "gateway");
const egressName = `acp-test-egress-${suffix}`;
const modelName = `acp-test-model-${suffix}`;
const baseName = `acp-test-base-${suffix}`;
const origin = "http://teardown.example";
const token = "deterministic-teardown-fixture";
const componentLabel = "org.agent-connect.component";
const sessionLabel = "org.agent-connect.session";
// The fault wrapper below is placed on PATH under the engine's own name.
// Resolve the real binary first, or the wrapper would call itself.
const realEngine = (
  await exec("sh", ["-c", 'command -v "$1"', "lookup", engine])
).stdout.trim();
const children = new Set();
const sockets = new Set();
const sessionDirs = [];
const sharedContainers = [];
const sharedNetworks = [];
const reports = [];
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function command(bin, args, options = {}) {
  return (
    await exec(bin, args, {
      timeout: 15000,
      maxBuffer: 1024 * 1024,
      ...options,
    })
  ).stdout.trim();
}
const runEngine = (args) => command(realEngine, args);
function immutableId(output) {
  assert.match(output, /^[a-f0-9]{64}$/i, "expected an immutable engine id");
  return output;
}
function missingResource(error) {
  // A missing resource proves cleanup; a daemon failure does not. Docker says
  // "No such container:", "No such network:" and "network ... not found". Podman
  // says "no such container", "no such object" and "unable to find network
  // with name or ID ...".
  const text = `${error.stderr ?? ""}\n${error.message ?? ""}`;
  return /no such (?:container|network|object)\b|unable to find network with name or ID|network\b.*\bnot found/i.test(
    text,
  );
}
async function inspect(kind, name) {
  try {
    return JSON.parse(await runEngine(["inspect", "--type", kind, name]))[0];
  } catch (error) {
    if (missingResource(error)) return null;
    throw error;
  }
}
// Rootless Podman drops the egress network when the last other container
// leaves it, so the gateway keeps a companion alive for as long as it serves.
// That companion is not a session resource: session cleanup leaves it, and a
// stopped gateway removes it with the egress.
const keepaliveOwner = "acp-egress-keepalive";
const keepaliveName = (egress) => `${egress}-keepalive`;
function assertBoundedLogs(container) {
  const logs = container.HostConfig.LogConfig;
  if (engine === "podman") {
    // The journal keeps the egress's lines after the container is gone, and
    // journald applies its own size limit. Docker rotates a json-file.
    assert.equal(logs.Type, "journald");
    return;
  }
  assert.equal(logs.Config["max-size"], "10m");
}
async function assertKeepaliveServing(egress) {
  if (engine !== "podman") return null;
  const keepalive = await inspect("container", keepaliveName(egress));
  assert.equal(
    keepalive?.State.Running,
    true,
    "the egress keepalive stays up while the gateway serves; it is not a session leak",
  );
  assert.equal(keepalive.Config.Labels?.[componentLabel], keepaliveOwner);
  return keepalive;
}
async function assertKeepaliveGone(egress) {
  if (engine !== "podman") return;
  assert.equal(
    await inspect("container", keepaliveName(egress)),
    null,
    "the gateway removes its egress keepalive when it stops",
  );
}
// Isolated HOME so the run has no harness state. engineEnv puts back the
// paths a rootless engine needs to reach the same image store.
function childEnv(dir, extra = {}) {
  return {
    ...engineEnv(),
    PATH: process.env.PATH,
    HOME: dir,
    LANG: "C.UTF-8",
    ...extra,
  };
}
async function waitFor(predicate, label, timeout = 20000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    if (await predicate()) return;
    await sleep(50);
  }
  throw new Error(`timed out: ${label}; diagnostics ${root}`);
}
async function freePort() {
  const server = createServer();
  await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
  const port = server.address().port;
  await new Promise((resolve) => server.close(resolve));
  return port;
}
async function stop(child) {
  if (await stopFixtureChild(child, { graceMs: 30000 }))
    throw new Error(
      "Gateway did not exit during the TERM grace period; KILL exit confirmed",
    );
}
async function sessions(dir) {
  const path = join(dir, "state/sessions");
  return await readdir(path).catch((error) => {
    if (error.code === "ENOENT") return [];
    throw error;
  });
}
async function sessionResources(dir) {
  const resources = [];
  for (const session of await sessions(dir)) {
    assert.match(session, /^[a-f0-9-]{36}$/i);
    for (const [kind, name] of [
      ["container", `acp-sess-${session}`],
      ["network", `acp-sess-net-${session}`],
    ]) {
      const resource = await inspect(kind, name);
      resources.push({ session, kind, name, resource });
    }
  }
  return resources;
}
function assertOwned({ session, kind, resource }) {
  const labels = kind === "network" ? resource.Labels : resource.Config.Labels;
  assert.equal(
    labels?.[componentLabel],
    "acp-session",
    "refusing cleanup of an unowned resource",
  );
  assert.equal(
    labels?.[sessionLabel],
    session,
    "refusing cleanup of a replaced session name",
  );
  return immutableId(resource.Id);
}

await copyFile(sourceBinary, binary);
await chmod(binary, 0o755);
await mkdir(join(root, "bin"));
await mkdir(join(root, "logs"), { mode: 0o700 });
// The gateway looks the engine up on PATH by name. This wrapper is that name,
// and it forwards to the real binary. It can reject a create or drop a create
// response, which is how the startup cases exercise recovery.
const wrapper = join(root, "bin", engine);
await writeFile(
  wrapper,
  `#!/bin/sh
if { [ "$1" = create ] && [ "$ACP_TEARDOWN_FAULT" = reject ]; }; then
  echo "Injected container-create rejection" >&2
  exit 1
fi
if { [ "$1" = create ] && [ "$ACP_TEARDOWN_FAULT" = lost-box ]; } || { [ "$1" = network ] && [ "$2" = create ] && [ "$ACP_TEARDOWN_FAULT" = lost-network ]; }; then
  "$ACP_REAL_ENGINE" "$@" >/dev/null
  status=$?
  if [ "$status" = 0 ]; then echo "Injected lost create response" >&2; exit 1; fi
  exit "$status"
fi
if [ "$1" = create ] && [ "$ACP_TEARDOWN_FAULT" = delay ]; then
  "$ACP_REAL_ENGINE" "$@"
  status=$?
  touch "$ACP_TEARDOWN_MARKER"
  sleep 3
  exit "$status"
fi
exec "$ACP_REAL_ENGINE" "$@"
`,
);
await chmod(wrapper, 0o755);
// CI's Docker is rootful, which serve refuses unless the configuration
// accepts it. Rootless Podman is not rootful and needs no acceptance. The
// rest of the gateway comes from flags.
const serveConfig = join(root, "serve-config.json");
await writeFile(
  serveConfig,
  JSON.stringify({
    ...(engine === "docker" ? { allow_rootful_engine: true } : {}),
    box_refresh: false,
  }),
  { mode: 0o600 },
);

function serveArgs(dir, egress, port) {
  return [
    "serve",
    "--config",
    serveConfig,
    "--boxed",
    "--harness",
    "codex",
    "--harness-home",
    join(dir, "home"),
    "--mock-root",
    dir,
    "--mock-container",
    modelName,
    "--egress-container",
    egress,
    "--box-image",
    image,
    "--tools",
    join(repo, "examples/acp-chat/tools.json"),
    "--state-dir",
    join(dir, "state"),
    "--listen",
    `127.0.0.1:${port}`,
    "--allow-origin",
    origin,
    "--headless-static-bearer",
    "--token",
    token,
    "--resume-grace-secs",
    "1",
  ];
}

// A crashed gateway leaves its egress. The next start does not trust it: a
// service manager that killed the previous run may have left it unwatched and
// still reported running. The new gateway replaces it (a new ID, the old one
// gone), with its restart policy and bounded logs, and removes it
// when that gateway stops. On Podman the keepalive is replaced and removed
// with the egress.
async function restartAfterCrash() {
  const mode = "restart-after-crash";
  const dir = join(root, mode);
  sessionDirs.push(dir);
  await mkdir(join(dir, "home"), { recursive: true, mode: 0o700 });
  await seedCodexMock(join(dir, "home"), root);
  async function serve() {
    let log = "";
    const child = spawn(binary, serveArgs(dir, egressName, await freePort()), {
      stdio: ["ignore", "ignore", "pipe"],
      env: childEnv(dir),
    });
    children.add(child);
    child.stderr.on("data", (data) => {
      log += data;
    });
    await waitFor(() => log.includes("listening"), `${mode} listening`, 60000);
    return child;
  }
  const crashed = await serve();
  const egress = await inspect("container", egressName);
  const keepalive = await assertKeepaliveServing(egressName);
  crashed.kill("SIGKILL");
  await waitFor(() => crashed.exitCode !== null || crashed.signalCode, mode);
  children.delete(crashed);
  assert.equal((await inspect("container", egress.Id))?.State.Running, true);
  await runEngine(["stop", egress.Id]);
  const next = await serve();
  const taken = await inspect("container", egressName);
  // A start never trusts an egress an earlier run left: a service manager
  // that killed that run may have left it unwatched, reported running.
  assert.notEqual(
    taken.Id,
    egress.Id,
    "a starting gateway replaces the egress an earlier run left",
  );
  assert.equal(
    await inspect("container", egress.Id),
    null,
    "the earlier egress is removed, not left beside the new one",
  );
  if (keepalive) {
    const replaced = await assertKeepaliveServing(egressName);
    assert.notEqual(
      replaced.Id,
      keepalive.Id,
      "a starting gateway replaces the keepalive an earlier run left",
    );
    assert.equal(
      await inspect("container", keepalive.Id),
      null,
      "the earlier keepalive is removed, not left beside the new one",
    );
  }
  assert.equal(taken.State.Running, true);
  assert.equal(taken.HostConfig.RestartPolicy.Name, "unless-stopped");
  assertBoundedLogs(taken);
  await stop(next);
  children.delete(next);
  assert.equal(
    await inspect("container", egressName),
    null,
    "the gateway removes its egress when it stops",
  );
  await assertKeepaliveGone(egressName);
  reports.push({ mode, replacedOnStart: true, removedAtStop: true });
  console.log(`OK gateway teardown ${mode}`);
}

async function runCase(mode) {
  const active = mode.endsWith("active") || mode === "cancel-then-bye";
  const startupFailure =
    mode.startsWith("startup-") && mode !== "startup-shutdown";
  // The gateway refuses to take over a container it does not own.
  const preflightFailure = mode === "startup-unowned-egress";
  const dir = join(root, mode);
  sessionDirs.push(dir); // Register before any allocation/readiness failure.
  await mkdir(join(dir, "home"), { recursive: true, mode: 0o700 });
  await seedCodexMock(join(dir, "home"), root);
  const port = await freePort();
  const fault =
    {
      "startup-box-failure": "reject",
      "startup-lost-box-response": "lost-box",
      "startup-lost-network-response": "lost-network",
      "startup-shutdown": "delay",
    }[mode] ?? "";
  let log = "";
  const child = spawn(
    binary,
    serveArgs(dir, preflightFailure ? modelName : egressName, port),
    {
      stdio: ["ignore", "ignore", "pipe"],
      env: childEnv(dir, {
        PATH: `${join(root, "bin")}:${process.env.PATH}`,
        ACP_REAL_ENGINE: realEngine,
        ACP_TEARDOWN_FAULT: fault,
        ACP_TEARDOWN_MARKER: join(dir, "created"),
      }),
    },
  );
  children.add(child);
  child.stderr.on("data", (data) => {
    log += data;
  });
  child.on("error", (error) => {
    log += String(error);
  });
  let socket;
  try {
    if (preflightFailure) {
      await waitFor(
        () => child.exitCode !== null,
        `${mode} preflight rejection`,
      );
      assert.notEqual(child.exitCode, 0);
      assert.ok(
        !log.includes("listening"),
        "unsafe egress is rejected before listening",
      );
      assert.match(log, /egress/i);
      assert.equal(
        (await sessions(dir)).length,
        0,
        "preflight allocates no session resources",
      );
      for (const id of sharedContainers)
        assert.equal((await inspect("container", id))?.State.Running, true);
      reports.push({
        mode,
        rejectedBeforeListening: true,
        gatewayOnlyCleanup: true,
        sharedPeersRunning: true,
      });
      console.log(`OK gateway teardown ${mode}`);
      return;
    }
    await waitFor(() => log.includes("listening"), `${mode} listening`);
    socket = new WebSocket(
      `ws://127.0.0.1:${port}/acp`,
      ["agent-connect.resume.v1", `bearer.${token}`],
      { origin },
    );
    sockets.add(socket);
    let initialized = false,
      streaming = false,
      closed = false,
      sessionId,
      terminal,
      sequence = 0;
    const send = (message) =>
      socket.send(JSON.stringify({ t: "m", s: ++sequence, m: message }));
    socket.on("error", () => {});
    socket.on("close", () => {
      closed = true;
    });
    socket.on("message", (raw) => {
      const frame = JSON.parse(String(raw));
      if (frame.t === "attached")
        send({
          jsonrpc: "2.0",
          id: 1,
          method: "initialize",
          params: { protocolVersion: 1, clientCapabilities: {} },
        });
      if (frame.t !== "m") return;
      socket.send(JSON.stringify({ t: "a", s: frame.s }));
      const message = frame.m;
      if (message.id === 1 && !message.error) {
        initialized = true;
        if (active)
          send({
            jsonrpc: "2.0",
            id: 2,
            method: "session/new",
            params: { cwd: ".", mcpServers: [] },
          });
      }
      if (message.id === 2) {
        sessionId = message.result?.sessionId;
        if (sessionId)
          send({
            jsonrpc: "2.0",
            id: 3,
            method: "session/prompt",
            params: {
              sessionId,
              prompt: [{ type: "text", text: "SPIKE-SLOW" }],
            },
          });
      }
      if (
        message.method === "session/update" &&
        message.params.update.sessionUpdate === "agent_message_chunk"
      )
        streaming = true;
      if (message.id === 3) terminal = message.result ?? message.error;
    });
    await new Promise((resolve, reject) => {
      socket.once("open", resolve);
      socket.once("error", reject);
    });
    socket.send(JSON.stringify({ t: "attach" }));
    if (mode === "startup-shutdown") {
      await waitFor(
        () =>
          access(join(dir, "created")).then(
            () => true,
            () => false,
          ),
        "box allocated before startup shutdown",
      );
      child.kill("SIGTERM");
    } else {
      await waitFor(
        () => (startupFailure ? closed : active ? streaming : initialized),
        `${mode} ready`,
      );
      assert.equal(
        (await sessions(dir)).length,
        1,
        "one session was allocated",
      );
      if (mode === "cancel-then-bye") {
        send({
          jsonrpc: "2.0",
          method: "session/cancel",
          params: { sessionId },
        });
        await waitFor(() => terminal, "cancel terminal");
        assert.equal(terminal.stopReason, "cancelled");
        const retained = await sessionResources(dir);
        assert.ok(
          retained.every(({ resource }) => resource),
          "cancel keeps the reusable box/network",
        );
        assert.ok(
          retained.find(({ kind }) => kind === "container").resource.State
            .Running,
        );
        socket.send(JSON.stringify({ t: "bye" }));
      } else if (mode.startsWith("bye"))
        socket.send(JSON.stringify({ t: "bye" }));
      else if (mode.startsWith("expiry")) socket.terminate();
      else if (mode.startsWith("shutdown")) child.kill("SIGTERM");
    }
    await waitFor(
      async () =>
        (await sessionResources(dir)).every(
          ({ resource }) => resource === null,
        ),
      `${mode} gateway-only cleanup`,
      30000,
    );
    assert.equal(
      (await sessions(dir)).length,
      1,
      "startup allocated exactly one session",
    );
    if (mode.startsWith("shutdown") || mode === "startup-shutdown") {
      await waitFor(
        () => child.exitCode !== null,
        `${mode} clean gateway exit`,
      );
      assert.equal(child.exitCode, 0);
      assert.equal(
        await inspect("container", egressName),
        null,
        "the gateway removes its egress when it stops",
      );
      await assertKeepaliveGone(egressName);
    } else if (child.exitCode === null && child.signalCode === null) {
      // Session cleanup is done and the gateway is still serving. The
      // keepalive belongs to that gateway, so it is still running.
      await assertKeepaliveServing(egressName);
    }
    for (const id of sharedContainers)
      assert.equal(
        (await inspect("container", id))?.State.Running,
        true,
        "shared fixture peers survive session teardown",
      );
    reports.push({ mode, gatewayOnlyCleanup: true, sharedPeersRunning: true });
    console.log(`OK gateway teardown ${mode}`);
  } finally {
    socket?.terminate();
    await stop(child);
    await writeFile(join(dir, "gateway.log"), log);
  }
}

let failure;
try {
  // Podman prints the name. Cleanup removes by ID so a reused name cannot be
  // deleted in its place; inspect reports that ID on both engines.
  await runEngine(["network", "create", "--internal", baseName]);
  sharedNetworks.push(
    immutableId(
      await runEngine([
        "inspect",
        "--type",
        "network",
        "--format",
        "{{.Id}}",
        baseName,
      ]),
    ),
  );
  sharedContainers.push(
    immutableId(
      await runEngine([
        "run",
        "--detach",
        "--name",
        modelName,
        "--network",
        sharedNetworks[0],
        ...ownerIdentity(`${process.getuid()}:${process.getgid()}`),
        "--entrypoint",
        "node",
        "--mount",
        `type=bind,src=${join(repo, "deploy/gateway/test/fixtures/mock-model/server.mjs")},dst=/fixture.mjs,readonly`,
        "--mount",
        `type=bind,src=${join(root, "logs")},dst=/log`,
        "-e",
        "MOCK_HOST=0.0.0.0",
        "-e",
        "MOCK_PORT=18931",
        "-e",
        "MOCK_LOG=/log/model.jsonl",
        image,
        "/fixture.mjs",
      ]),
    ),
  );
  for (const mode of [
    "bye-idle",
    "expiry-idle",
    "shutdown-idle",
    "bye-active",
    "expiry-active",
    "shutdown-active",
    "cancel-then-bye",
    "startup-unowned-egress",
    "startup-box-failure",
    "startup-lost-box-response",
    "startup-lost-network-response",
    "startup-shutdown",
  ])
    await runCase(mode);
  await restartAfterCrash();
} catch (error) {
  failure = error;
} finally {
  // This cleanup happens only after assertions: it cannot supply passing evidence.
  for (const socket of sockets) socket.terminate();
  for (const child of children)
    await stop(child).catch((error) => {
      failure ??= error;
    });
  for (const dir of sessionDirs) {
    const resources = await sessionResources(dir).catch((error) => {
      failure ??= error;
      return [];
    });
    const owned = [];
    for (const resource of resources.filter(({ resource }) => resource)) {
      try {
        owned.push({ ...resource, id: assertOwned(resource) });
      } catch (error) {
        failure ??= error;
      }
    }
    for (const resource of owned.filter(({ kind }) => kind === "container"))
      await runEngine(["rm", "--force", resource.id]).catch((error) => {
        failure ??= error;
      });
    for (const resource of owned.filter(({ kind }) => kind === "network")) {
      for (const peer of [...sharedContainers, egressName])
        await runEngine([
          "network",
          "disconnect",
          "--force",
          resource.id,
          peer,
        ]).catch(() => {});
      await runEngine(["network", "rm", resource.id]).catch((error) => {
        failure ??= error;
      });
    }
  }
  // A gateway that did not exit cleanly leaves its egress behind, and on
  // Podman the keepalive that holds the egress network open. A rejected
  // start can leave a keepalive named for the container it refused.
  if (engine === "podman") {
    for (const name of [egressName, modelName])
      await runEngine(["rm", "--force", keepaliveName(name)]).catch(() => {});
  }
  await runEngine(["rm", "--force", egressName]).catch(() => {});
  for (const id of sharedContainers.reverse())
    await runEngine(["rm", "--force", id]).catch((error) => {
      failure ??= error;
    });
  for (const id of sharedNetworks)
    await runEngine(["network", "rm", id]).catch((error) => {
      failure ??= error;
    });
  await writeFile(
    join(root, "report.json"),
    JSON.stringify({ reports, failure: failure?.stack ?? null }, null, 2),
  );
  console.log(`Teardown diagnostics: ${root}`);
}
if (failure) throw failure;
