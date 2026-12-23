import type { Query, QueryClient } from "@tanstack/react-query";
import { isMessageListCurrent, listChangedMessages } from "@/lib/api";
import type { MessageListRow, MessageSummary } from "@/lib/api";
import { MESSAGES_PAGE_SIZE, type MessagesInfiniteData } from "./useMessagesQuery";

/**
 * Keeps loaded ["messages", ...] lists in step with the database without
 * reloading every page. Both ways in fall back to invalidating the list
 * whenever the outcome is not certain.
 */

/** Newest first, ids breaking ties: the order `list_messages` returns. */
function compareNewestFirst(a: MessageSummary, b: MessageSummary) {
  return b.date - a.date || (b.id < a.id ? -1 : b.id > a.id ? 1 : 0);
}

/**
 * Bring the rows of `changedIds` in line with `current`, their present state
 * in this list; an id missing from `current` has left the list. Every other
 * row stays in its page, so page params and the next-page cursor stay valid.
 * Messages older than the loaded range are left for the next page.
 *
 * Returns null when the pages alone cannot tell what the list should be.
 */
export function mergeChangedMessages(
  data: MessagesInfiniteData,
  changedIds: ReadonlySet<string>,
  current: MessageSummary[],
): MessagesInfiniteData | null {
  const incoming = new Map(current.map((message) => [message.id, message]));
  let changed = false;
  const pages = data.pages.map((page) => page.flatMap((row) => {
    if (!changedIds.has(row.id)) return [row];
    changed = true;
    const next = incoming.get(row.id);
    // Moved within the list: taken out here, inserted at its new place below.
    if (!next || next.date !== row.date) return [];
    incoming.delete(row.id);
    return [next];
  }));

  // A short last page means "no more pages" (see getNextPageParam).
  const hasMore = (data.pages[data.pages.length - 1]?.length ?? 0) >= MESSAGES_PAGE_SIZE;
  for (const message of incoming.values()) {
    const page = pages.find((rows) =>
      rows.length > 0 && compareNewestFirst(message, rows[rows.length - 1]) < 0);
    if (page) {
      page.splice(page.findIndex((row) => compareNewestFirst(message, row) < 0), 0, message);
      changed = true;
    } else if (!hasMore) {
      return null;
    }
  }
  if (hasMore && pages[pages.length - 1].length < MESSAGES_PAGE_SIZE) return null;
  return changed ? { ...data, pages } : data;
}

/** Folder scope of a list key (see messagesQueryKey), or null if unknown. */
function listScope(query: Query) {
  const [, folderId, folderIds, filter] = query.queryKey;
  if (typeof folderId !== "string" || !folderId) return null;
  if (filter !== "all" && filter !== "unread") return null;
  return {
    folderId,
    folderIds: Array.isArray(folderIds) ? folderIds as string[] : undefined,
    unreadOnly: filter === "unread",
  };
}

/** The list's rows, unless a fetch is running or due and will replace them. */
function settledData(query: Query): MessagesInfiniteData | null {
  if (query.state.fetchStatus !== "idle" || query.state.isInvalidated) return null;
  return (query.state.data as MessagesInfiniteData | undefined) ?? null;
}

export function canMergeChangedMessages(query: Query) {
  return query.isActive() && listScope(query) !== null && settledData(query) !== null;
}

function sameRows(
  a: MessagesInfiniteData,
  b: MessagesInfiniteData,
  ids: ReadonlySet<string>,
) {
  if (a === b) return true;
  const pick = (data: MessagesInfiniteData) =>
    data.pages.flatMap((page) => page.filter((row) => ids.has(row.id)));
  const [left, right] = [pick(a), pick(b)];
  return left.length === right.length && left.every((row, index) => row === right[index]);
}

async function tryMerge(queryClient: QueryClient, query: Query, ids: ReadonlySet<string>) {
  const scope = listScope(query);
  const before = settledData(query);
  if (!scope || !before) return false;
  const current = await listChangedMessages(
    scope.folderId,
    [...ids],
    scope.folderIds,
    scope.unreadOnly,
  );
  const latest = settledData(query);
  // A fetch started meanwhile, or the user acted on one of these messages:
  // the answer may be older than what the list shows.
  if (!latest || !sameRows(before, latest, ids)) return false;
  const merged = mergeChangedMessages(latest, ids, current);
  if (!merged) return false;
  if (merged !== latest) {
    // Only these rows are fresh, so the list keeps its age. It still has to
    // move: the reader re-checks the open message when it does.
    queryClient.setQueryData(query.queryKey, merged, {
      updatedAt: query.state.dataUpdatedAt + 1,
    });
  }
  return true;
}

function reload(queryClient: QueryClient, query: Query) {
  return queryClient.invalidateQueries({ queryKey: query.queryKey, exact: true });
}

/** Merge the present state of `ids` into one loaded list, or reload it. */
export async function syncChangedMessages(
  queryClient: QueryClient,
  query: Query,
  ids: ReadonlySet<string>,
) {
  const merged = await tryMerge(queryClient, query, ids).catch(() => false);
  if (!merged) await reload(queryClient, query);
}

function listRow(message: MessageSummary): MessageListRow {
  const flags = (message.is_read ? 1 : 0)
    | (message.is_starred ? 2 : 0)
    | (message.is_draft ? 4 : 0)
    | (message.has_attachments ? 8 : 0);
  return [message.id, message.thread_id, message.updated_at, flags];
}

async function isCurrent(query: Query) {
  const scope = listScope(query);
  const data = settledData(query);
  if (!scope || !data) return false;
  const lastPage = data.pages[data.pages.length - 1];
  return isMessageListCurrent(
    scope.folderId,
    data.pages.flat().map(listRow),
    (lastPage?.length ?? 0) < MESSAGES_PAGE_SIZE,
    scope.folderIds,
    scope.unreadOnly,
  );
}

/**
 * Reload the open lists that no longer match the database; one comparison
 * per list, however many pages it has loaded. Lists off screen are marked
 * stale and reload when they are shown again.
 */
export async function refreshOutdatedMessageLists(queryClient: QueryClient) {
  void queryClient.invalidateQueries({ queryKey: ["messages"], type: "inactive" });
  const active = queryClient.getQueryCache().findAll({ queryKey: ["messages"], type: "active" });
  await Promise.all(active.map(async (query) => {
    if (!await isCurrent(query).catch(() => false)) await reload(queryClient, query);
  }));
}
