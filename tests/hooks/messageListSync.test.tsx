import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { MessageSummary } from "../../src/lib/api";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { invoke } from "@tauri-apps/api/core";
import { createMailNewCoalescer } from "../../src/components/StatusBar";
import {
  mergeChangedMessages,
  refreshOutdatedMessageLists,
} from "../../src/hooks/queries/messageListSync";
import {
  MESSAGES_PAGE_SIZE,
  messagesQueryKey,
  nextMessagesCursor,
  patchMessagesCache,
  useMessagesQuery,
  type MessagesInfiniteData,
} from "../../src/hooks/queries/useMessagesQuery";

const mockInvoke = vi.mocked(invoke);

function msg(id: string, date: number, extra: Partial<MessageSummary> = {}): MessageSummary {
  return {
    id,
    account_id: "account-1",
    remote_id: `remote-${id}`,
    message_id_header: null,
    in_reply_to: null,
    references_header: null,
    thread_id: null,
    subject: id,
    snippet: "",
    from_address: "sender@example.com",
    from_name: "Sender",
    to_list: [],
    cc_list: [],
    bcc_list: [],
    has_attachments: false,
    is_read: false,
    is_starred: false,
    is_draft: false,
    date,
    remote_version: null,
    is_deleted: false,
    deleted_at: null,
    created_at: 0,
    updated_at: 0,
    ...extra,
  };
}

const newestFirst = (a: MessageSummary, b: MessageSummary) =>
  b.date - a.date || (b.id < a.id ? -1 : 1);

/** `count` messages dated 10, 20, ... newest first. */
function mailbox(count: number) {
  return Array.from({ length: count }, (_, i) =>
    msg(`m${String(count - i).padStart(5, "0")}`, (count - i) * 10));
}

function paged(rows: MessageSummary[]): MessagesInfiniteData {
  const data: MessagesInfiniteData = { pages: [], pageParams: [] };
  for (let i = 0; i < Math.max(rows.length, 1); i += MESSAGES_PAGE_SIZE) {
    data.pageParams.push(nextMessagesCursor(data.pages));
    data.pages.push(rows.slice(i, i + MESSAGES_PAGE_SIZE));
  }
  return data;
}

const idsOf = (data: MessagesInfiniteData | null) => data!.pages.flat().map((m) => m.id);

describe("mergeChangedMessages", () => {
  it("puts new mail on top and keeps every other page and param", () => {
    const data = paged(mailbox(150));
    const merged = mergeChangedMessages(data, new Set(["new"]), [msg("new", 9_999)])!;
    expect(idsOf(merged)[0]).toBe("new");
    expect(merged.pages.map((page) => page.length)).toEqual([51, 50, 50]);
    expect(merged.pages[1]).toEqual(data.pages[1]);
    expect(merged.pageParams).toEqual(data.pageParams);
    expect(nextMessagesCursor(merged.pages)).toEqual(nextMessagesCursor(data.pages));
  });

  it("orders date ties by id descending", () => {
    const data = paged([msg("d", 20), msg("b", 20), msg("a", 10)]);
    const merged = mergeChangedMessages(
      data,
      new Set(["c", "e"]),
      [msg("e", 20), msg("c", 20)],
    );
    expect(idsOf(merged)).toEqual(["e", "d", "c", "b", "a"]);
  });

  it("inserts older mail inside the loaded range, also on a page border", () => {
    const rows = mailbox(100);
    const data = paged(rows);
    const middle = msg("middle", rows[70].date + 1);
    const border = msg("border", rows[50].date + 1);
    const merged = mergeChangedMessages(data, new Set(["middle", "border"]), [border, middle]);
    expect(idsOf(merged)).toEqual([...rows, middle, border].sort(newestFirst).map((m) => m.id));
  });

  it("leaves mail older than the loaded range to the next page", () => {
    const data = paged(mailbox(100));
    expect(mergeChangedMessages(data, new Set(["old"]), [msg("old", 1)])).toBe(data);
  });

  it("updates, moves and removes rows without duplicating them", () => {
    const data = paged([msg("c", 30), msg("b", 20), msg("a", 10)]);
    const merged = mergeChangedMessages(
      data,
      new Set(["a", "b", "c"]),
      [msg("a", 40), msg("b", 20, { is_read: true })],
    )!;
    expect(idsOf(merged)).toEqual(["a", "b"]);
    expect(merged.pages.flat()[1].is_read).toBe(true);
  });

  it("gives up when the end of the list is not certain", () => {
    // Appending below a complete list: rows between may not be loaded.
    expect(mergeChangedMessages(paged([msg("b", 20)]), new Set(["a"]), [msg("a", 10)])).toBeNull();
    // A full last page that shrinks would read as "no more pages".
    const full = paged(mailbox(100));
    expect(mergeChangedMessages(full, new Set([full.pages[1][3].id]), [])).toBeNull();
    // A removal higher up is fine.
    expect(idsOf(mergeChangedMessages(full, new Set([full.pages[0][3].id]), []))).toHaveLength(99);
  });
});

describe("open message lists", () => {
  let client: QueryClient;
  let db: MessageSummary[];
  let calls: string[];
  let unmount: (() => void) | null = null;

  beforeEach(() => {
    client = new QueryClient({ defaultOptions: { queries: { retry: false } } });
    calls = [];
    mockInvoke.mockReset();
    mockInvoke.mockImplementation(async (command, args) => {
      calls.push(command);
      const params = args as Record<string, unknown>;
      const listed = db
        .filter((m) => !params.unreadOnly || !m.is_read)
        .sort(newestFirst);
      switch (command) {
        case "list_messages": {
          const before = params.before as { date: number; id: string } | null;
          return listed
            .filter((m) => !before || newestFirst(m, msg(before.id, before.date)) > 0)
            .slice(0, params.limit as number);
        }
        case "list_changed_messages":
          return listed.filter((m) => (params.messageIds as string[]).includes(m.id));
        case "is_message_list_current": {
          const rows = params.rows as [string, string | null, number, number][];
          const stored = listed.slice(0, rows.length + (params.complete ? 1 : 0));
          return stored.length === rows.length
            && stored.every((m, i) => m.id === rows[i][0]
              && m.updated_at === rows[i][2]
              && Number(m.is_read) === (rows[i][3] & 1));
        }
        default:
          return undefined;
      }
    });
  });

  afterEach(() => {
    unmount?.();
    unmount = null;
    client.clear();
  });

  function open(folderIds?: string[], unreadOnly = false, data?: MessagesInfiniteData) {
    const key = messagesQueryKey("inbox", folderIds, unreadOnly);
    if (data) client.setQueryData(key, data);
    const wrapper = ({ children }: { children: ReactNode }) => (
      <QueryClientProvider client={client}>{children}</QueryClientProvider>
    );
    const hook = renderHook(() => useMessagesQuery("inbox", folderIds, unreadOnly), { wrapper });
    unmount = hook.unmount;
    return { ...hook, ids: () => hook.result.current.data.map((m) => m.id) };
  }

  async function mailNew(payload: object) {
    const coalescer = createMailNewCoalescer(client);
    await act(async () => {
      coalescer.push({ account_id: "account-1", folder_ids: ["inbox"], ...payload });
      await coalescer.settle();
      // React Query tells observers in a later task.
      await new Promise((resolve) => setTimeout(resolve, 0));
    });
    coalescer.cancel();
  }

  it("shows one new mail in a list of 100 pages with a single request", async () => {
    db = mailbox(100 * MESSAGES_PAGE_SIZE);
    const list = open(undefined, false, paged(db));
    expect(calls).toEqual([]);

    db.push(msg("new", 999_999));
    await mailNew({ message_ids: ["new"] });
    expect(calls).toEqual(["list_changed_messages"]);
    expect(list.ids()).toEqual([...db].sort(newestFirst).map((m) => m.id));

    // The end of the pass finds the list up to date.
    calls.length = 0;
    await act(() => refreshOutdatedMessageLists(client));
    expect(calls).toEqual(["is_message_list_current"]);

    // The next page still continues after the last loaded row.
    await act(async () => { await list.result.current.fetchNextPage(); });
    expect(mockInvoke).toHaveBeenLastCalledWith("list_messages", expect.objectContaining({
      before: { date: 10, id: "m00001" },
    }));
  });

  it("merges into unified and unread-only lists", async () => {
    db = mailbox(3);
    const list = open(["inbox", "inbox-2"], true);
    await waitFor(() => expect(list.ids()).toHaveLength(3));
    calls.length = 0;
    db.push(msg("unread", 100), msg("read", 110, { is_read: true }));
    db[0].is_read = true;
    await mailNew({ folder_ids: ["inbox-2"], message_ids: ["unread", "read", db[0].id] });
    expect(calls).toEqual(["list_changed_messages"]);
    expect(mockInvoke).toHaveBeenLastCalledWith("list_changed_messages", expect.objectContaining({
      folderIds: ["inbox", "inbox-2"],
      unreadOnly: true,
    }));
    expect(list.ids()).toEqual(["unread", "m00002", "m00001"]);
  });

  it("updates existing rows for a thread refresh", async () => {
    db = mailbox(3);
    const list = open();
    await waitFor(() => expect(list.ids()).toHaveLength(3));
    db[1] = { ...db[1], thread_id: "merged" };
    calls.length = 0;
    await mailNew({ rethreaded_message_ids: [db[1].id] });
    expect(calls).toEqual(["list_changed_messages"]);
    expect(list.result.current.data[1].thread_id).toBe("merged");
    expect(list.ids()).toHaveLength(3);
  });

  it("reloads when ids are missing, too many, or the request fails", async () => {
    db = mailbox(3);
    const list = open();
    await waitFor(() => expect(list.ids()).toHaveLength(3));
    const many = Array.from({ length: 201 }, (_, i) => `x${i}`);
    for (const payload of [{}, { message_ids: many }, { message_ids: ["a"], folder_ids: [] }]) {
      calls.length = 0;
      db.push(msg(`new-${db.length}`, 1_000 + db.length));
      await mailNew(payload);
      await waitFor(() => expect(list.ids()).toHaveLength(db.length));
      expect(calls).toEqual(["list_messages"]);
    }

    mockInvoke.mockImplementationOnce(async () => { throw new Error("offline"); });
    db.push(msg("late", 5_000));
    await mailNew({ message_ids: ["late"] });
    await waitFor(() => expect(list.ids()[0]).toBe("late"));
  });

  it("keeps an optimistic change to another row made while the request runs", async () => {
    db = mailbox(3);
    const list = open();
    await waitFor(() => expect(list.ids()).toHaveLength(3));
    calls.length = 0;
    const original = mockInvoke.getMockImplementation()!;
    mockInvoke.mockImplementationOnce(async (command, args) => {
      patchMessagesCache(client, (page) => page.filter((m) => m.id !== "m00002"));
      return original(command, args);
    });
    db.push(msg("new", 100));
    await mailNew({ message_ids: ["new"] });
    expect(calls).toEqual(["list_changed_messages"]);
    expect(list.ids()).toEqual(["new", "m00003", "m00001"]);
  });

  it("reloads when a changed row was touched, or a fetch started, meanwhile", async () => {
    db = mailbox(3);
    const list = open();
    await waitFor(() => expect(list.ids()).toHaveLength(3));
    const original = mockInvoke.getMockImplementation()!;
    const interruptions = [
      () => patchMessagesCache(client, (page) =>
        page.map((m) => (m.id === "m00003" ? { ...m, is_starred: true } : m))),
      () => { void client.invalidateQueries({ queryKey: ["messages"] }); },
    ];
    for (const interrupt of interruptions) {
      calls.length = 0;
      mockInvoke.mockImplementationOnce(async (command, args) => {
        interrupt();
        return original(command, args);
      });
      await mailNew({ message_ids: ["m00003"] });
      await waitFor(() => expect(client.isFetching()).toBe(0));
      expect(calls).toContain("list_messages");
      expect(list.result.current.data[0].is_starred).toBe(false);
    }
  });

  it("reloads after a pass that removed mail without an event", async () => {
    db = mailbox(3);
    const list = open();
    await waitFor(() => expect(list.ids()).toHaveLength(3));
    db.splice(1, 1);
    calls.length = 0;
    await act(() => refreshOutdatedMessageLists(client));
    await waitFor(() => expect(list.ids()).toHaveLength(2));
    expect(calls).toEqual(["is_message_list_current", "list_messages"]);
  });
});
