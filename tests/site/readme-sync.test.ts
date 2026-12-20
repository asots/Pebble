import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import {
  buildRsEnvKeys,
  dotenvKeys,
  engineMinimum,
  readmeEnvTableKeys,
  readmeMajors,
  readmeNodeVersions,
  readmeTreeChildren,
  semverMajor,
  workflowPnpmVersions,
} from "./repoFacts";

const root = process.cwd();
const read = (path: string) => readFileSync(join(root, path), "utf8");
const readmes = ["README.md", "README.zh-CN.md"];
const pkg = JSON.parse(read("package.json")) as {
  scripts: Record<string, string>;
  engines?: { node?: string };
  dependencies: Record<string, string>;
  devDependencies: Record<string, string>;
};
const scripts = Object.keys(pkg.scripts);
const directories = (path: string) =>
  readdirSync(join(root, path), { withFileTypes: true })
    .filter((entry) => entry.isDirectory())
    .map((entry) => entry.name);
const crates = directories("crates");
const sorted = (items: string[]) => [...items].sort();

/** Name in the README's tech stack → the package whose major it states. */
const STACK: Record<string, string> = { Tauri: "@tauri-apps/api", React: "react", "Tailwind CSS": "tailwindcss" };

function documentedScripts(readme: string) {
  return [...new Set([...readme.matchAll(/`pnpm ([a-z0-9:_-]+)`|^pnpm ([a-z0-9:_-]+)\r?$/gm)].map(
    (match) => match[1] ?? match[2],
  ))];
}

function missingScripts(documented: string[], available: string[]) {
  return documented.filter((script) => script !== "install" && !available.includes(script));
}

describe.each(readmes)("%s stays in sync with the repository", (name) => {
  const readme = readFileSync(join(root, name), "utf8");

  it("lists every workspace crate in the project structure", () => {
    const missing = crates.filter((crate) => !readme.includes(`${crate}/`));
    expect(missing).toEqual([]);
  });

  it("does not list a crate that no longer exists", () => {
    const listed = [...readme.matchAll(/\b(pebble-[a-z-]+)\//g)].map((match) => match[1]);
    expect(listed.filter((crate) => !crates.includes(crate))).toEqual([]);
  });

  it("only documents pnpm scripts that exist", () => {
    const documented = documentedScripts(readme);
    expect(documented.length).toBeGreaterThan(0);
    expect(missingScripts(documented, scripts)).toEqual([]);
  });

  it.each(["check:i18n", "build:windows", "build:macos", "build:linux"])(
    "detects removal of the documented %s script",
    (script) => {
      expect(missingScripts(documentedScripts(readme), scripts.filter((key) => key !== script))).toEqual([script]);
    },
  );

  it("states engines.node as its Node prerequisite", () => {
    const min = engineMinimum(pkg.engines?.node ?? "");
    const stated = readmeNodeVersions(readme);
    expect(stated.length).toBeGreaterThan(0);
    expect(stated).toEqual(stated.map(() => min));
  });

  it("states the pnpm major the workflows pin", () => {
    const pinned = readdirSync(join(root, ".github/workflows")).flatMap((file) =>
      workflowPnpmVersions(read(`.github/workflows/${file}`)).map((pin) => pin.split(".")[0]),
    );
    expect(pinned.length).toBeGreaterThan(0);
    expect(/^- pnpm (\d+)\b/m.exec(readme)?.[1]).toBe(pinned[0]);
  });

  it("documents exactly the OAuth variables build.rs embeds and .env.example shows", () => {
    const embedded = sorted(buildRsEnvKeys(read("src-tauri/build.rs")));
    expect(embedded.length).toBeGreaterThan(0);
    expect(sorted(dotenvKeys(read(".env.example")))).toEqual(embedded);
    expect(sorted(readmeEnvTableKeys(readme))).toEqual(embedded);
  });

  it.each(Object.entries(STACK))("states the %s major from package.json (%s)", (label, dependency) => {
    const range = pkg.dependencies[dependency] ?? pkg.devDependencies[dependency];
    const major = semverMajor(range ?? "");
    expect(major).not.toBeNull();
    const stated = readmeMajors(readme, label);
    expect(stated.length).toBeGreaterThan(0);
    expect(stated).toEqual(stated.map(() => major));
  });

  it("lists exactly the src/ directories in the project structure", () => {
    expect(sorted(readmeTreeChildren(readme, "src"))).toEqual(sorted(directories("src")));
  });
});
