import { test } from "node:test";
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import { resolve } from "node:path";
import {
  containerDriverProblems,
  directDockerProblems,
} from "./container-engine-guard.mjs";

const problems = (source) =>
  directDockerProblems("scripts/example.mjs", source);

test("a script that drives the shared engine helper is clean", () => {
  assert.deepEqual(
    problems(`import { engine } from "./container-engine.mjs";
spawn(engine, ["run", "--detach", "box"]);
command(engine, ["network", "create", "base"]);
`),
    [],
  );
});

test("resolving docker on PATH is rejected", () => {
  const found =
    problems(`const real = (await exec("sh", ["-c", "command -v docker"])).stdout.trim();
await real(["inspect", "box"]);
`);
  assert.equal(found.length, 1);
  assert.match(found[0], /example\.mjs:1: resolves docker by name/);
});

test("which docker is the same lookup", () => {
  const found = problems(
    `const real = spawnSync("sh", ["-c", "which docker"]);\n`,
  );
  assert.equal(found.length, 1);
  assert.match(found[0], /resolves docker by name/);
});

test("spawning the docker binary is rejected, across a line break too", () => {
  const found = problems(`await command(
  "docker",
  ["rm", "-f", name],
);
execFileSync("docker", ["info"]);
`);
  assert.equal(found.length, 2);
  assert.match(found[0], /example\.mjs:1: spawns the docker binary/);
  assert.match(found[1], /example\.mjs:5: spawns the docker binary/);
});

test("an imitation binary may look docker up so it can delegate", () => {
  assert.deepEqual(
    problems(`import { writeFile } from "node:fs/promises";
import { join } from "node:path";
import { spawnSync } from "node:child_process";
const real = spawnSync("sh", ["-c", "command -v docker"], { encoding: "utf8" }).stdout.trim();
await writeFile(join(bin, "docker"), \`#!/bin/sh\\nexec '\${real}' "$@"\\n\`);
`),
    [],
  );
});

test("the rootless engine stub only imitates docker", async () => {
  const source = await readFile(
    new URL("./rootless-engine-stub.mjs", import.meta.url),
    "utf8",
  );
  assert.deepEqual(
    directDockerProblems("scripts/rootless-engine-stub.mjs", source),
    [],
  );
});

test("a wrapper that also drives containers may not look docker up", () => {
  const found =
    problems(`const real = (await exec("sh", ["-c", "command -v docker"])).stdout.trim();
await writeFile(join(root, "bin/docker"), "#!/bin/sh\\n");
await runEngine(["network", "create", name]);
`);
  assert.equal(found.length, 1);
  assert.match(found[0], /resolves docker by name/);
});

test("naming docker in an assertion or an engine choice is not a lookup", () => {
  assert.deepEqual(
    problems(`assert.equal(binary, "docker");
env.AGENT_CONNECT_CONTAINER_ENGINE = "docker";
await writeFile(join(bin, "docker"), "#!/bin/sh\\nexit 0\\n");
`),
    [],
  );
});

test("this repository's scripts drive containers through container-engine.mjs", () => {
  assert.deepEqual(
    containerDriverProblems(resolve(import.meta.dirname, "..")),
    [],
  );
});
