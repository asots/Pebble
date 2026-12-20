// Parsers behind the repository sync checks (readme-sync, ci-sync). Each rule
// has positive and negative cases in repoFacts.test.ts, so a check fails on
// real drift and not on harmless formatting.

export type Version = { major: number; minor: number };

export const normalizeNewlines = (text: string) => text.replace(/\r\n?/g, "\n");

export const compareVersions = (a: Version, b: Version) => a.major - b.major || a.minor - b.minor;

const stripYamlScalar = (raw: string) =>
  raw
    .replace(/\s+#.*$/, "")
    .trim()
    .replace(/^(['"])(.*)\1$/, "$2");

/** Lowest Node an `engines.node` range allows. Only `>=X[.Y[.Z]]` and `^X[.Y[.Z]]`. */
export function engineMinimum(range: string): Version {
  const match = /^\s*(?:>=|\^)\s*v?(\d+)(?:\.(\d+))?(?:\.\d+)?\s*$/.exec(range);
  if (!match) throw new Error(`unsupported engines.node range "${range}" (use >=X.Y)`);
  return { major: Number(match[1]), minor: Number(match[2] ?? 0) };
}

/**
 * Whether an actions/setup-node `node-version` is at least `min`. A bare major
 * ("22") or "22.x" installs the newest release of that line. Aliases such as
 * "lts/*" or expressions can't be checked and count as not satisfying.
 */
export function nodeSpecSatisfies(spec: string, min: Version): boolean {
  const match = /^v?(\d+)(?:\.(\d+|x))?(?:\.(?:\d+|x))?$/.exec(spec.trim());
  if (!match) return false;
  const major = Number(match[1]);
  const minor = match[2] === undefined || match[2] === "x" ? Infinity : Number(match[2]);
  return major > min.major || (major === min.major && minor >= min.minor);
}

export function workflowNodeVersions(yaml: string): string[] {
  return [...normalizeNewlines(yaml).matchAll(/^\s*node-version:\s*(.+)$/gm)].map((m) => stripYamlScalar(m[1]));
}

/** The `version:` given to each pnpm/action-setup step; "" when a step pins none. */
export function workflowPnpmVersions(yaml: string): string[] {
  const lines = normalizeNewlines(yaml).split("\n");
  const versions: string[] = [];
  lines.forEach((line, i) => {
    const uses = line.search(/uses:\s*pnpm\/action-setup@/);
    if (uses < 0) return;
    let version = "";
    for (const next of lines.slice(i + 1)) {
      const dash = /^(\s*)-\s/.exec(next);
      if (dash && dash[1].length < uses) break;
      if (/^\S/.test(next)) break;
      const match = /^\s*version:\s*(.+)$/.exec(next);
      if (match) {
        version = stripYamlScalar(match[1]);
        break;
      }
    }
    versions.push(version);
  });
  return versions;
}

/** Single-line `run:` commands of one job, in order (`run: |` blocks are skipped). */
export function jobRunCommands(yaml: string, job: string): string[] {
  const lines = normalizeNewlines(yaml).split("\n");
  const start = lines.findIndex((line) => line === `  ${job}:`);
  if (start < 0) throw new Error(`job "${job}" not found`);
  const commands: string[] = [];
  for (const line of lines.slice(start + 1)) {
    if (/^ {0,2}\S/.test(line)) break;
    const run = /^\s*(?:-\s+)?run:\s*(.+)$/.exec(line);
    if (run && !/^[|>][-+]?\s*$/.test(run[1])) commands.push(stripYamlScalar(run[1]));
  }
  return commands;
}

export function compareChecks(ci: string[], local: string[], ciOnly: Record<string, string>) {
  return {
    missingLocally: ci.filter((command) => !(command in ciOnly) && !local.includes(command)),
    notInCi: local.filter((command) => !ci.includes(command)),
    staleExemptions: Object.keys(ciOnly).filter((command) => !ci.includes(command)),
  };
}

/**
 * Lowest Node that can run a package.json script, when the script runs a
 * TypeScript file with plain `node` (type stripping: 22.6 behind
 * --experimental-strip-types, on by default from 22.18). `null` otherwise.
 */
export function nodeNeededForScript(command: string): Version | null {
  let needed: Version | null = null;
  for (const part of command.split(/&&|\|\||[;|]/)) {
    const words = part
      .trim()
      .split(/\s+/)
      .filter((word) => !/^[A-Za-z_][A-Za-z0-9_]*=/.test(word));
    if (words[0] !== "node") continue;
    if (words.some((word) => /^(?:--import|--loader|--experimental-loader|--require|-r)(?:=|$)/.test(word))) continue;
    const file = words.slice(1).find((word) => !word.startsWith("-"));
    if (!file || !/\.[cm]?ts$/.test(file)) continue;
    const version = words.includes("--experimental-strip-types") ? { major: 22, minor: 6 } : { major: 22, minor: 18 };
    if (!needed || compareVersions(version, needed) > 0) needed = version;
  }
  return needed;
}

/** Every version number on the README's "- Node.js …" prerequisite line. */
export function readmeNodeVersions(readme: string): Version[] {
  const line = normalizeNewlines(readme)
    .split("\n")
    .find((l) => /^\s*-\s*Node\.js\b/.test(l));
  if (!line) return [];
  return [...line.matchAll(/(?<![\w.])(\d+)(?:\.(\d+))?(?:\.\d+)?(?![\w.])/g)].map((m) => ({
    major: Number(m[1]),
    minor: Number(m[2] ?? 0),
  }));
}

/** Major of a plain npm version or range ("^19.0.0", "~2.12.5", "20.0.0-rc.1"); null for anything else. */
export function semverMajor(range: string): number | null {
  const match = /^\s*(?:[~^=]|>=?)?\s*v?(\d+)(?:\.(?:\d+|x|\*)){0,2}(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?\s*$/.exec(range);
  return match ? Number(match[1]) : null;
}

/** Every "<name> <major>" mention in the README, e.g. "React 19". */
export function readmeMajors(readme: string, name: string): number[] {
  const escaped = name.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
  return [...readme.matchAll(new RegExp(`(?<![\\w-])${escaped} (\\d+)(?:\\.\\d+)*(?![\\w.])`, "g"))].map((m) =>
    Number(m[1]),
  );
}

export function buildRsEnvKeys(source: string): string[] {
  const list = /for\s+key\s+in\s+\[([^\]]*)\]/.exec(source);
  return list ? [...list[1].matchAll(/"([A-Z][A-Z0-9_]*)"/g)].map((m) => m[1]) : [];
}

/** Keys in a .env example, commented-out (optional) ones included. */
export function dotenvKeys(text: string): string[] {
  return [...normalizeNewlines(text).matchAll(/^\s*#?\s*([A-Z][A-Z0-9_]*)=/gm)].map((m) => m[1]);
}

/** SCREAMING_SNAKE names in the first column of a README table. */
export function readmeEnvTableKeys(readme: string): string[] {
  return [...normalizeNewlines(readme).matchAll(/^\|\s*`([A-Z][A-Z0-9]*_[A-Z0-9_]+)`\s*\|/gm)].map((m) => m[1]);
}

/** Directories listed one level under `<parent>/` in the README's project tree. */
export function readmeTreeChildren(readme: string, parent: string): string[] {
  const lines = normalizeNewlines(readme).split("\n");
  const start = lines.findIndex((line) => line.startsWith(`|-- ${parent}/`) || line.startsWith(`\`-- ${parent}/`));
  if (start < 0) return [];
  const children: string[] = [];
  for (const line of lines.slice(start + 1)) {
    const child = /^\| {3}[|`]-- ([^/\s]+)\//.exec(line);
    if (child) children.push(child[1]);
    else if (!line.startsWith("|   ")) break;
  }
  return children;
}
