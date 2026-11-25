// Scripts that run containers take the engine from scripts/container-engine.mjs
// (AGENT_CONNECT_CONTAINER_ENGINE, else docker). Looking docker up by name, or
// spawning the docker binary, skips that choice, so a Podman-only machine
// never runs the script. `npm run lint` fails the script until it goes through
// the shared helper.
//
// A test stub that only imitates an engine binary may still look docker up,
// so the imitation can hand unknown commands to the real one. That lookup is
// not the stub driving containers. scripts/rootless-engine-stub.mjs is the
// case this allows.
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

// This check and its fixtures name the docker binary on purpose.
const SELF = [
  "scripts/container-engine-guard.mjs",
  "scripts/container-engine-guard.test.mjs",
];

// `command -v docker` / `which docker`, including a quoted name.
const LOOKUP = /command\s+-v\s+["']?docker["']?|\bwhich\s+["']?docker["']?/;
// A process spawn whose program is the literal docker binary. `command` is the
// local helper these scripts use for that spawn.
const SPAWN =
  /\b(?:spawnSync|spawn|execFileSync|execFile|exec|command)\s*\(\s*["']docker["']/;
// Container argv passed to a call in this process. A stand-in's shell says
// `[ "$1" = run ]`, which is not an argument array, so writing that text does
// not count as driving the engine.
const DRIVES =
  /\(\s*(?:[A-Za-z0-9_.]+\s*,\s*)?\[\s*["'](?:build|container|create|exec|image|inspect|kill|logs|network|rm|run|start|stop|volume)["']/;
// Writes a replacement binary named docker or podman.
const STAND_IN =
  /join\([^)]*["'](?:docker|podman)["']\s*\)|["'][^"'\n]*\/(?:docker|podman)["']/;

function hits(source, pattern) {
  const global = new RegExp(
    pattern.source,
    pattern.flags.includes("g") ? pattern.flags : `${pattern.flags}g`,
  );
  return [...source.matchAll(global)];
}

function located(path, source, pattern, message) {
  return hits(source, pattern).map((match) => {
    const line = source.slice(0, match.index).split("\n").length;
    return `${path}:${line}: ${message}`;
  });
}

// Problems in one script. `path` is only the label in the message.
export function directDockerProblems(path, source) {
  const imitation = STAND_IN.test(source) && !DRIVES.test(source);
  const problems = [];
  if (!imitation)
    problems.push(
      ...located(
        path,
        source,
        LOOKUP,
        "resolves docker by name; drive the engine through scripts/container-engine.mjs",
      ),
    );
  problems.push(
    ...located(
      path,
      source,
      SPAWN,
      "spawns the docker binary; drive the engine through scripts/container-engine.mjs",
    ),
  );
  return problems;
}

function scannedFiles(repo) {
  return execFileSync("git", ["ls-files", "-z", "scripts"], {
    cwd: repo,
    encoding: "utf8",
  })
    .split("\0")
    .filter((path) => path && !SELF.includes(path));
}

export function containerDriverProblems(
  repo = resolve(import.meta.dirname, ".."),
) {
  const problems = [];
  for (const path of scannedFiles(repo)) {
    let source;
    try {
      source = readFileSync(join(repo, path), "utf8");
    } catch {
      continue; // Deleted in the working tree, or not text we can read.
    }
    problems.push(...directDockerProblems(path, source));
  }
  return problems;
}

if (
  process.argv[1] &&
  import.meta.url === pathToFileURL(resolve(process.argv[1])).href
) {
  const problems = containerDriverProblems();
  for (const problem of problems) console.error(problem);
  if (problems.length) process.exitCode = 1;
  else
    console.log(
      "Container drivers take their engine from scripts/container-engine.mjs",
    );
}
