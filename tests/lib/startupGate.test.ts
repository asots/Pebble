import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { waitForStartup, type StartupStage } from "@/lib/startupGate";
import { dismissSplash, SPLASH_FADE_MS } from "@/App";

describe("waitForStartup", () => {
  it("reports each new stage and resolves when ready", async () => {
    const stages: StartupStage[] = [
      { stage: "migrating", done: 0, total: 2 },
      { stage: "migrating", done: 0, total: 2 },
      { stage: "migrating", done: 1, total: 2 },
      { stage: "ready" },
    ];
    const invoke = vi.fn(async () => stages.shift());
    const seen: StartupStage[] = [];
    await waitForStartup((s) => seen.push(s), invoke, 0);
    expect(seen).toEqual([
      { stage: "migrating", done: 0, total: 2 },
      { stage: "migrating", done: 1, total: 2 },
      { stage: "ready" },
    ]);
  });

  it("rejects with the backend message when startup failed", async () => {
    const invoke = vi.fn(async () => ({ stage: "failed", message: "disk full" }));
    await expect(waitForStartup(() => {}, invoke, 0)).rejects.toThrow("disk full");
  });

  it("treats a backend without the command as ready", async () => {
    const invoke = vi.fn(async () => { throw new Error("unknown command"); });
    await expect(waitForStartup(() => {}, invoke, 0)).resolves.toBeUndefined();
  });

  describe("status event", () => {
    // Long enough that only the event can explain a second query.
    const NO_POLL = 60_000;

    it("queries again when the backend announces a change", async () => {
      let stage: StartupStage = { stage: "starting" };
      let announce = () => {};
      const stop = vi.fn();
      const invoke = vi.fn(async () => stage);
      const seen: StartupStage[] = [];
      const done = waitForStartup((s) => seen.push(s), invoke, NO_POLL, async (onChange) => {
        announce = onChange;
        return stop;
      });
      await vi.waitFor(() => expect(invoke).toHaveBeenCalledTimes(2));

      stage = { stage: "migrating", done: 1, total: 2 };
      announce();
      await vi.waitFor(() => expect(seen).toContainEqual(stage));
      expect(stop).not.toHaveBeenCalled();

      stage = { stage: "ready" };
      announce();
      await done;
      expect(seen.map((s) => s.stage)).toEqual(["starting", "migrating", "ready"]);
      expect(stop).toHaveBeenCalledTimes(1);
    });

    it("notices a change made before the subscription was active", async () => {
      let stage: StartupStage = { stage: "starting" };
      let activate = (_stop: () => void) => {};
      const invoke = vi.fn(async () => stage);
      const done = waitForStartup(() => {}, invoke, NO_POLL, () => new Promise((resolve) => { activate = resolve; }));
      await vi.waitFor(() => expect(invoke).toHaveBeenCalledTimes(1));
      stage = { stage: "ready" };
      activate(() => {});
      await expect(done).resolves.toBeUndefined();
    });

    it("notices a change announced while a query is running", async () => {
      let announce = () => {};
      const answers: Array<(stage: StartupStage) => void> = [];
      const invoke = vi.fn(() => new Promise((resolve) => { answers.push(resolve); }));
      const done = waitForStartup(() => {}, invoke, NO_POLL, (onChange) => {
        announce = onChange;
        return new Promise(() => {});
      });
      announce();
      answers[0]({ stage: "starting" });
      await vi.waitFor(() => expect(answers).toHaveLength(2));
      answers[1]({ stage: "ready" });
      await expect(done).resolves.toBeUndefined();
    });

    it("falls back to polling when it cannot subscribe", async () => {
      const stages: StartupStage[] = [{ stage: "starting" }, { stage: "ready" }];
      const invoke = vi.fn(async () => stages.shift());
      await waitForStartup(() => {}, invoke, 0, () => Promise.reject(new Error("no events")));
      expect(invoke).toHaveBeenCalledTimes(2);
    });

    it("unsubscribes when the subscription completes after startup", async () => {
      let activate = (_stop: () => void) => {};
      const stop = vi.fn();
      await waitForStartup(() => {}, async () => ({ stage: "ready" }), NO_POLL, () => new Promise((resolve) => { activate = resolve; }));
      activate(stop);
      await vi.waitFor(() => expect(stop).toHaveBeenCalledTimes(1));
    });

    it("listens for the event the backend emits", () => {
      const name = /STARTUP_STATUS_EVENT: &str = "([^"]+)"/.exec(
        readFileSync(join(process.cwd(), "src-tauri/src/startup.rs"), "utf8"),
      )?.[1];
      expect(name).toBeTruthy();
      expect(readFileSync(join(process.cwd(), "src/lib/startupGate.ts"), "utf8")).toContain(`"${name}"`);
    });
  });
});

describe("dismissSplash", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.spyOn(console, "info").mockImplementation(() => {});
    document.body.innerHTML = `<style id="splash-style"></style>
      <div id="splash" class="is-migrating is-indeterminate"><div class="splash-line-fill"></div></div>`;
  });

  afterEach(() => {
    vi.useRealTimers();
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    document.body.innerHTML = "";
  });

  it("starts fading at once and removes the splash after the fade", () => {
    dismissSplash();
    const splash = document.getElementById("splash");
    expect(splash?.className).toBe("is-done is-leaving");
    vi.advanceTimersByTime(SPLASH_FADE_MS - 1);
    expect(document.getElementById("splash")).toBe(splash);
    vi.advanceTimersByTime(1);
    expect(document.getElementById("splash")).toBeNull();
    expect(document.getElementById("splash-style")).toBeNull();
  });

  it("skips the fade when motion is reduced", () => {
    vi.stubGlobal("matchMedia", () => ({ matches: true }));
    dismissSplash();
    vi.advanceTimersByTime(0);
    expect(document.getElementById("splash")).toBeNull();
  });

  it("fades for as long as the CSS transition in index.html", () => {
    const html = readFileSync(join(process.cwd(), "index.html"), "utf8");
    const seconds = /#splash \{[^}]*transition: opacity ([\d.]+)s/.exec(html)?.[1];
    expect(Number(seconds) * 1000).toBe(SPLASH_FADE_MS);
  });
});
