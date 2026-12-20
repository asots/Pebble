import { describe, expect, it } from "vitest";
import {
  buildRsEnvKeys,
  compareChecks,
  dotenvKeys,
  engineMinimum,
  jobRunCommands,
  nodeNeededForScript,
  nodeSpecSatisfies,
  readmeEnvTableKeys,
  readmeMajors,
  readmeNodeVersions,
  readmeTreeChildren,
  semverMajor,
  workflowNodeVersions,
  workflowPnpmVersions,
} from "./repoFacts";

const v = (major: number, minor = 0) => ({ major, minor });

describe("engineMinimum", () => {
  it.each([
    [">=22.18", v(22, 18)],
    [">=22.18.0", v(22, 18)],
    ["^22.18.0", v(22, 18)],
    [">= 22", v(22)],
    [">=v24.1.3", v(24, 1)],
  ])("%s → %o", (range, expected) => expect(engineMinimum(range)).toEqual(expected));

  it.each(["22", "*", "latest", ">=22.18 <25", "^22.18.0-rc.1", "~22.18", "18 || 20"])("rejects %s", (range) =>
    expect(() => engineMinimum(range)).toThrow(/unsupported/),
  );
});

describe("nodeSpecSatisfies", () => {
  const min = v(22, 18);
  it.each(["22", "22.x", "22.18", "22.18.0", "22.20.1", "v22", "23", "24", "24.0.0"])("%s satisfies >=22.18", (spec) =>
    expect(nodeSpecSatisfies(spec, min)).toBe(true),
  );
  it.each(["20", "21.x", "22.5", "22.17.1", "18", "lts/*", "node", "latest", "${{ matrix.node }}", ""])(
    "%s does not",
    (spec) => expect(nodeSpecSatisfies(spec, min)).toBe(false),
  );
});

describe("workflow parsing", () => {
  const yaml = [
    "jobs:",
    "  audit:",
    "    steps:",
    "      - run: cargo audit",
    "  test:",
    "    steps:",
    "      - name: Set up pnpm",
    "        uses: pnpm/action-setup@b906affcce14559ad1aafd4ab0e942779e9f58b1 # v4",
    "        with:",
    "          version: 9.12.3",
    "      - uses: pnpm/action-setup@v4",
    "      - name: Node",
    "        uses: actions/setup-node@v4",
    "        with:",
    "          node-version: '22' # LTS",
    "          node-version-file: .nvmrc",
    "      - name: Deps",
    "        run: |",
    "          sudo apt-get install -y rpm",
    "      - name: Lint",
    '        run: "cargo fmt --check"',
    "      - run: pnpm test",
    "  later:",
    "    steps:",
    "      - run: pnpm build",
  ].join("\r\n");

  it("reads node-version values, quotes and comments removed, ignoring node-version-file", () =>
    expect(workflowNodeVersions(yaml)).toEqual(["22"]));

  it("reads each pnpm/action-setup version, '' when unpinned", () =>
    expect(workflowPnpmVersions(yaml)).toEqual(["9.12.3", ""]));

  it("reads one job's single-line run commands only", () => {
    expect(jobRunCommands(yaml, "test")).toEqual(["cargo fmt --check", "pnpm test"]);
    expect(jobRunCommands(yaml, "audit")).toEqual(["cargo audit"]);
  });

  it("fails loudly when the job is missing", () =>
    expect(() => jobRunCommands(yaml, "tests")).toThrow(/not found/));
});

describe("compareChecks", () => {
  const ciOnly = { "pnpm install --frozen-lockfile": "setup" };

  it("passes when the lists agree apart from exemptions", () =>
    expect(compareChecks(["pnpm install --frozen-lockfile", "pnpm test"], ["pnpm test"], ciOnly)).toEqual({
      missingLocally: [],
      notInCi: [],
      staleExemptions: [],
    }));

  it("reports CI checks missing locally, local checks CI never runs and stale exemptions", () =>
    expect(compareChecks(["cargo fmt --check"], ["pnpm check:i18n"], ciOnly)).toEqual({
      missingLocally: ["cargo fmt --check"],
      notInCi: ["pnpm check:i18n"],
      staleExemptions: ["pnpm install --frozen-lockfile"],
    }));

  it("treats a changed flag as a different command", () =>
    expect(compareChecks(["cargo test --workspace --all-targets"], ["cargo test --workspace"], {})).toEqual({
      missingLocally: ["cargo test --workspace --all-targets"],
      notInCi: ["cargo test --workspace"],
      staleExemptions: [],
    }));
});

describe("nodeNeededForScript", () => {
  it.each([
    ["node scripts/check-i18n-keys.ts", v(22, 18)],
    ["node scripts/a.mts --fix", v(22, 18)],
    ["FOO=1 node scripts/a.cts", v(22, 18)],
    ["node --experimental-strip-types scripts/a.ts", v(22, 6)],
    ["vite build && node scripts/a.ts", v(22, 18)],
  ])("%s needs %o", (command, expected) => expect(nodeNeededForScript(command)).toEqual(expected));

  it.each([
    "node scripts/build-tauri.mjs",
    "node scripts/a.js",
    "tsx scripts/a.ts",
    "node --import tsx scripts/a.ts",
    "node --import=tsx scripts/a.ts",
    "node -r ts-node/register scripts/a.ts",
    "vitest run",
    "tsc && vite build",
    "NO_STRIP=1 tauri build --bundles appimage,deb,rpm",
  ])("%s needs nothing special", (command) => expect(nodeNeededForScript(command)).toBeNull());
});

describe("readmeNodeVersions", () => {
  it.each([
    ["- Node.js 22.18 or newer", [v(22, 18)]],
    ["- Node.js 22 (18 or newer works)", [v(22), v(18)]],
    ["- Node.js 22（18 及以上即可）", [v(22), v(18)]],
    ["- Node.js 22.18.1+", [v(22, 18)]],
  ])("%s", (line, expected) => expect(readmeNodeVersions(`# Title\n\n- Rust (stable)\n${line}\n- pnpm 9\n`)).toEqual(expected));

  it("ignores other lines and returns nothing without a Node.js line", () => {
    expect(readmeNodeVersions("- pnpm 9\n- Rust 1.80\nNode.js 12 is mentioned in prose")).toEqual([]);
  });
});

describe("semverMajor", () => {
  it.each([
    ["^19.0.0", 19],
    ["~2.12.5", 2],
    ["1.7.6", 1],
    ["20.0.0-rc.1", 20],
    ["^20.0.0-beta.3+build.7", 20],
    [">=4", 4],
    ["4.x", 4],
  ])("%s → %d", (range, major) => expect(semverMajor(range)).toBe(major));

  it.each(["*", "latest", "workspace:^1.0.0", "npm:react@19", ">=18 <20", "18 || 19", "github:foo/bar", ""])(
    "%s → null",
    (range) => expect(semverMajor(range)).toBeNull(),
  );
});

describe("readmeMajors", () => {
  const readme = "| Desktop shell | Tauri 2 |\n| Frontend | React 19, TypeScript |\n| Styling | Tailwind CSS 4.1 and app CSS |\nReact frontend, Preact 10, React-Native 0";
  it("finds every '<name> <major>' mention", () => {
    expect(readmeMajors(readme, "Tauri")).toEqual([2]);
    expect(readmeMajors(readme, "React")).toEqual([19]);
    expect(readmeMajors(readme, "Tailwind CSS")).toEqual([4]);
  });
  it("finds nothing for a name without a version", () => expect(readmeMajors(readme, "TypeScript")).toEqual([]));
});

describe("env var lists", () => {
  it("reads the build.rs key array", () => {
    const source = 'fn main() {\n    for key in [\n        "GOOGLE_CLIENT_ID",\n        "MICROSOFT_CLIENT_SECRET",\n    ] {\n';
    expect(buildRsEnvKeys(source)).toEqual(["GOOGLE_CLIENT_ID", "MICROSOFT_CLIENT_SECRET"]);
    expect(buildRsEnvKeys("fn main() {}")).toEqual([]);
  });

  it("reads .env keys, commented-out optional ones included, prose comments skipped", () => {
    const text = '# Create a "Desktop app" client at https://x.example/?a=b\r\nGOOGLE_CLIENT_ID=id\r\n# GOOGLE_CLIENT_SECRET=s\r\n#MICROSOFT_CLIENT_ID=x\r\n# Optional: lower_case=1\r\n';
    expect(dotenvKeys(text)).toEqual(["GOOGLE_CLIENT_ID", "GOOGLE_CLIENT_SECRET", "MICROSOFT_CLIENT_ID"]);
  });

  it("reads README table keys without picking up shortcut rows", () => {
    const readme = "| Variable | Description |\n| --- | --- |\n| `GOOGLE_CLIENT_ID` | id |\n| `MICROSOFT_CLIENT_SECRET` | optional |\n| `J` / `K` | Next |\n| `Ctrl+K` | Palette |\n| `ESC` | Close |\n";
    expect(readmeEnvTableKeys(readme)).toEqual(["GOOGLE_CLIENT_ID", "MICROSOFT_CLIENT_SECRET"]);
  });
});

describe("readmeTreeChildren", () => {
  const tree = [
    "Pebble/",
    "|-- src/                    React frontend",
    "|   |-- app/                App shell",
    "|   |-- features/           Inbox, compose,",
    "|   |                       snoozed, settings",
    "|   |   |-- nested/         not a direct child",
    "|   `-- stores/             Zustand stores",
    "|-- src-tauri/              Tauri app",
    "|-- crates/",
    "|   `-- pebble-core/        Shared types",
    "`-- site/                   Website",
  ].join("\r\n");

  it("lists direct children only, across continuation lines, stopping at the next entry", () => {
    expect(readmeTreeChildren(tree, "src")).toEqual(["app", "features", "stores"]);
    expect(readmeTreeChildren(tree, "crates")).toEqual(["pebble-core"]);
  });

  it("returns nothing for a missing or childless entry", () => {
    expect(readmeTreeChildren(tree, "lib")).toEqual([]);
    expect(readmeTreeChildren(tree, "site")).toEqual([]);
  });
});
