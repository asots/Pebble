import { useInfiniteQuery } from "@tanstack/react-query";
import { listStarredMessages } from "@/lib/api";
import type { MessageCursor, MessageSummary } from "@/lib/api";
import { nextMessagesCursor } from "./useMessagesQuery";

export const STARRED_MESSAGES_PAGE_SIZE = 50;

export const starredMessagesQueryKey = (accountId: string) =>
  ["starred-messages", accountId] as const;

/**
 * Starred messages, paged with a keyset cursor like `useMessagesQuery`. The
 * cursor is a position, not a count, so unstarring loaded rows (even the
 * last one) neither skips nor repeats rows on the next page.
 */
export function useStarredMessagesQuery(accountId: string | null) {
  const query = useInfiniteQuery({
    queryKey: starredMessagesQueryKey(accountId ?? ""),
    queryFn: ({ pageParam }) =>
      listStarredMessages(accountId!, STARRED_MESSAGES_PAGE_SIZE, 0, pageParam),
    initialPageParam: null as MessageCursor | null,
    getNextPageParam: (lastPage, allPages) =>
      lastPage.length < STARRED_MESSAGES_PAGE_SIZE
        ? undefined
        : nextMessagesCursor(allPages) ?? undefined,
    enabled: !!accountId,
    staleTime: 60_000,
  });

  return {
    data: query.data?.pages.flat() ?? [],
    loading: query.isLoading,
    error: query.error,
    hasNextPage: query.hasNextPage,
    isFetchingNextPage: query.isFetchingNextPage,
    fetchNextPage: query.fetchNextPage,
    refetch: query.refetch,
  };
}

export type StarredMessagesData = MessageSummary[];
