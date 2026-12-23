import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { beforeEach, describe, expect, it, vi } from "vitest";
import type { MessageSummary } from "../../src/lib/api";

vi.mock("@tauri-apps/api/core", () => ({
  invoke: vi.fn(),
}));

import { invoke } from "@tauri-apps/api/core";
import {
  STARRED_MESSAGES_PAGE_SIZE,
  starredMessagesQueryKey,
  useStarredMessagesQuery,
} from "../../src/hooks/queries/useStarredMessagesQuery";

const mockInvoke = vi.mocked(invoke);

function makeMessage(id: string, date = 1_700_000_000): MessageSummary {
  return {
    id,
    account_id: "account-1",
    remote_id: `remote-${id}`,
    thread_id: `thread-${id}`,
    subject: `Subject ${id}`,
    snippet: `Snippet ${id}`,
    from_address: "sender@example.com",
    from_name: "Sender",
    to_list: [],
    cc_list: [],
    bcc_list: [],
    has_attachments: false,
    is_read: true,
    is_starred: true,
    is_draft: false,
    date,
    remote_version: null,
    is_deleted: false,
    deleted_at: null,
    created_at: 1_700_000_000,
    updated_at: 1_700_000_000,
  };
}

function createWrapper() {
  const queryClient = new QueryClient({
    defaultOptions: {
      queries: {
        retry: false,
      },
    },
  });

  return ({ children }: { children: ReactNode }) => (
    <QueryClientProvider client={queryClient}>{children}</QueryClientProvider>
  );
}

describe("useStarredMessagesQuery", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("uses a stable starred query key", () => {
    expect(starredMessagesQueryKey("account-1")).toEqual(["starred-messages", "account-1"]);
  });

  it("pages with the last loaded message as the cursor", async () => {
    const firstPage = Array.from({ length: STARRED_MESSAGES_PAGE_SIZE }, (_, index) =>
      makeMessage(`m-${index + 1}`, 1_700_000_000 - index),
    );
    const secondPage = [makeMessage("m-51", 1_600_000_000)];
    mockInvoke.mockResolvedValueOnce(firstPage).mockResolvedValueOnce(secondPage);

    const { result } = renderHook(() => useStarredMessagesQuery("account-1"), {
      wrapper: createWrapper(),
    });

    await waitFor(() => expect(result.current.data).toHaveLength(STARRED_MESSAGES_PAGE_SIZE));
    expect(mockInvoke).toHaveBeenCalledWith("list_starred_messages", {
      accountId: "account-1",
      limit: STARRED_MESSAGES_PAGE_SIZE,
      offset: 0,
      before: null,
    });
    expect(result.current.hasNextPage).toBe(true);

    await act(async () => {
      await result.current.fetchNextPage();
    });

    await waitFor(() => expect(result.current.data).toHaveLength(STARRED_MESSAGES_PAGE_SIZE + 1));
    expect(mockInvoke).toHaveBeenLastCalledWith("list_starred_messages", {
      accountId: "account-1",
      limit: STARRED_MESSAGES_PAGE_SIZE,
      offset: 0,
      before: { date: 1_700_000_000 - (STARRED_MESSAGES_PAGE_SIZE - 1), id: "m-50" },
    });
    expect(result.current.hasNextPage).toBe(false);
  });

  it.each([
    ["without a refetch in between", false],
    ["after the list refetched", true],
  ])("neither skips nor repeats rows when loaded rows are unstarred %s", async (_name, refetch) => {
    let starred = Array.from({ length: 120 }, (_, index) =>
      // Dates tie in groups of three; ids break the tie, newest first.
      makeMessage(`m-${String(999 - index)}`, 1_700_000_000 - Math.floor(index / 3)),
    );
    mockInvoke.mockImplementation(async (_command, args) => {
      const { limit, offset, before } = args as {
        limit: number;
        offset: number;
        before: { date: number; id: string } | null;
      };
      return starred
        .filter(
          (m) =>
            !before || m.date < before.date || (m.date === before.date && m.id < before.id),
        )
        .slice(offset, offset + limit);
    });
    const { result } = renderHook(() => useStarredMessagesQuery("account-1"), {
      wrapper: createWrapper(),
    });
    await waitFor(() => expect(result.current.data).toHaveLength(STARRED_MESSAGES_PAGE_SIZE));

    // The first row and the row the cursor points at.
    const removed = new Set([starred[0].id, starred[STARRED_MESSAGES_PAGE_SIZE - 1].id]);
    starred = starred.filter((m) => !removed.has(m.id));
    if (refetch) {
      await act(async () => {
        await result.current.refetch();
      });
    }
    while (result.current.hasNextPage) {
      await act(async () => {
        await result.current.fetchNextPage();
      });
    }

    // StarredView hides the unstarred rows itself until the refetch.
    const shown = result.current.data.map((m) => m.id).filter((id) => !removed.has(id));
    expect(shown).toEqual(starred.map((m) => m.id));
  });
});
