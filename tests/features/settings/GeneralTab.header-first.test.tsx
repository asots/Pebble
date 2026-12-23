import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";
import { useHeaderFirstSync } from "../../../src/app/useHeaderFirstSync";
import GeneralTab from "../../../src/features/settings/GeneralTab";
import { setHeaderFirstSync } from "../../../src/lib/api";
import { readHeaderFirstSyncPreference, useUIStore } from "../../../src/stores/ui.store";

vi.mock("../../../src/features/compose/ScheduledSendsView", () => ({ default: () => null }));
vi.mock("../../../src/lib/api", () => ({
  getAutostartEnabled: vi.fn().mockResolvedValue(false),
  setHeaderFirstSync: vi.fn().mockResolvedValue(undefined),
}));

function Harness() {
  useHeaderFirstSync();
  return <GeneralTab />;
}

beforeEach(() => {
  vi.clearAllMocks();
  localStorage.clear();
});

it("keeps header-first sync off until it is turned on, and tells the backend", async () => {
  expect(readHeaderFirstSyncPreference()).toBe(false);
  expect(useUIStore.getState().headerFirstSync).toBe(false);
  render(<Harness />);
  await waitFor(() => expect(setHeaderFirstSync).toHaveBeenLastCalledWith(false));

  const checkbox = screen.getByRole("checkbox", { name: /before downloading their content \(experimental\)/ });
  fireEvent.click(checkbox);
  await waitFor(() => expect(setHeaderFirstSync).toHaveBeenLastCalledWith(true));
  expect(readHeaderFirstSyncPreference()).toBe(true);

  fireEvent.click(checkbox);
  await waitFor(() => expect(setHeaderFirstSync).toHaveBeenLastCalledWith(false));
  expect(readHeaderFirstSyncPreference()).toBe(false);
});
