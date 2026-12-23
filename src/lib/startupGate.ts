import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

/** Backend startup stage (src-tauri/src/startup.rs). */
export type StartupStage =
  | { stage: "starting" }
  | { stage: "migrating"; done: number; total: number }
  | { stage: "ready" }
  | { stage: "failed"; message: string };

/** Emitted by the backend after each stage change (STARTUP_STATUS_EVENT). */
const STATUS_EVENT = "startup:status";
/** Fallback for when the event can't be received. */
const POLL_MS = 120;

/**
 * Wait until the backend has opened the database (and finished upgrading
 * it, if an upgrade was pending), reporting each stage as it changes.
 * Resolves when ready; rejects with the backend's message if startup failed.
 * A backend without the status command counts as ready.
 *
 * The status event only prompts another query, so stages always come from one
 * place and in order. A query also follows once the subscription is active: a
 * change before that is seen by the query, a later one sends the event.
 */
export async function waitForStartup(
  onStage: (stage: StartupStage) => void = () => {},
  invokeFn: (cmd: string) => Promise<unknown> = (cmd) => invoke(cmd),
  pollMs = POLL_MS,
  subscribe: (onChange: () => void) => Promise<() => void> = (onChange) => listen(STATUS_EVENT, onChange),
): Promise<void> {
  let changed = false;
  let wake = () => {};
  const queryAgain = () => {
    changed = true;
    wake();
  };
  let finished = false;
  let unsubscribe: (() => void) | undefined;
  subscribe(queryAgain).then(
    (stop) => {
      if (finished) return stop();
      unsubscribe = stop;
      queryAgain();
    },
    () => {}, // Polling covers it.
  );

  let last = "";
  try {
    for (;;) {
      changed = false;
      let stage: StartupStage;
      try {
        stage = ((await invokeFn("get_startup_status")) as StartupStage | null) ?? { stage: "ready" };
      } catch {
        stage = { stage: "ready" };
      }
      const key = JSON.stringify(stage);
      if (key !== last) {
        last = key;
        onStage(stage);
      }
      if (stage.stage === "ready") return;
      if (stage.stage === "failed") throw new Error(stage.message);
      // Changed while the query was running: its answer may be out of date.
      if (changed) continue;
      await new Promise<void>((resolve) => {
        const timer = setTimeout(resolve, pollMs);
        wake = () => {
          clearTimeout(timer);
          resolve();
        };
      });
    }
  } finally {
    finished = true;
    unsubscribe?.();
  }
}

interface SplashApi {
  progress: (fraction: number | null, label: string, hint: string) => void;
  fail: (title: string, detail: string) => void;
}

/** The boot splash's progress API (index.html), when the splash is up. */
export function splashApi(): SplashApi | null {
  return (window as unknown as { __pebbleSplash?: SplashApi }).__pebbleSplash ?? null;
}
