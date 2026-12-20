import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { CHECKS } from "../../scripts/verify.mjs";
import {
  compareChecks,
  compareVersions,
  engineMinimum,
  jobRunCommands,
  nodeNeededForScript,
  nodeSpecSatisfies,
  workflowNodeVersions,
  workflowPnpmVersions,
} from "./repoFacts";

const root = process.cwd();
const read = (path: string) => readFileSync(join(root, path), "utf8");
const pkg = JSON.parse(read("package.json")) as { scripts: Record<string, string>; engines?: { node?: string } };
const workflows = readdirSync(join(root, ".github/workflows"))
  .filter((name) => /\.ya?ml$/.test(name))
  .map((name) => [name, read(`.github/workflows/${name}`)] as const);

/** Steps of the CI test job that `pnpm verify` deliberately leaves out. */
const CI_ONLY: Record<string, string> = {
  "pnpm install --frozen-lockfile": "dependency setup",
  "cargo test -p pebble --lib ipc_bindings": "repeats part of the workspace test run for a clearer failure",
  "pnpm ${{ matrix.build_script }}": "per-OS packaging; `pnpm build` is the local equivalent",
};

describe("pnpm verify", () => {
  it("is the package script", () => expect(pkg.scripts.verify).toBe("node scripts/verify.mjs"));

  it("runs exactly the checks of the CI test job", () => {
    const ci = jobRunCommands(read(".github/workflows/ci.yml"), "test");
    expect(compareChecks(ci, CHECKS, CI_ONLY)).toEqual({ missingLocally: [], notInCi: [], staleExemptions: [] });
  });
});

describe("Node version", () => {
  const min = engineMinimum(pkg.engines?.node ?? "");

  it("engines.node is high enough for every package script", () => {
    const tooOld = Object.entries(pkg.scripts)
      .filter(([, command]) => {
        const needed = nodeNeededForScript(command);
        return needed !== null && compareVersions(min, needed) < 0;
      })
      .map(([name]) => name);
    expect(tooOld).toEqual([]);
  });

  it.each(workflows)("%s sets up a Node that satisfies engines.node", (_, yaml) => {
    const specs = workflowNodeVersions(yaml);
    expect(specs.filter((spec) => !nodeSpecSatisfies(spec, min))).toEqual([]);
  });
});

describe("pnpm version", () => {
  it("every workflow pins the same pnpm version", () => {
    const pins = workflows.flatMap(([, yaml]) => workflowPnpmVersions(yaml));
    expect(pins.length).toBeGreaterThan(0);
    expect(pins.filter((pin) => !/^\d+\.\d+\.\d+$/.test(pin))).toEqual([]);
    expect(new Set(pins).size).toBe(1);
  });
});
