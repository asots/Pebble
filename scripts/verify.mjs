// Runs, in order, the checks the CI "test" job runs, and stops at the first
// failure. tests/site/ci-sync.test.ts fails when this list and
// .github/workflows/ci.yml disagree.
import { spawnSync } from "node:child_process";
import { pathToFileURL } from "node:url";

export const CHECKS = [
  "cargo fmt --check",
  "cargo clippy --workspace --all-targets -- -D warnings",
  "cargo test --workspace --all-targets",
  "pnpm test",
  "pnpm build:frontend",
];

function main() {
  for (const check of CHECKS) {
    console.log(`\n> ${check}`);
    const { status, error } = spawnSync(check, { shell: true, stdio: "inherit" });
    if (error || status !== 0) {
      console.error(`\nFailed: ${check}`);
      process.exit(status || 1);
    }
  }
  console.log(`\nAll ${CHECKS.length} checks passed.`);
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  main();
}
