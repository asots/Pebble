import { useCallback, useEffect, useRef, useState } from "react";
import { listen } from "@tauri-apps/api/event";
import { fetchMessageBody } from "@/lib/api";
import type { Message } from "@/lib/api";
import { describeError, type DescribedError } from "@/lib/extractErrorMessage";
import { isBodyMissing } from "@/lib/messageBody";

interface MissingBody {
  /** The content is not there; show `error` or a loading state instead. */
  missing: boolean;
  error: DescribedError | null;
  retry: () => void;
}

/**
 * Downloads the content of `message` while it is shown without one, then
 * calls `reload` so the view gets the complete message.
 */
export function useMissingBody(message: Message | null, enabled: boolean, reload: (id: string) => void): MissingBody {
  const id = message?.id ?? null;
  const missing = isBodyMissing(message);
  const [failure, setFailure] = useState<{ id: string; error: DescribedError } | null>(null);
  const [attempt, setAttempt] = useState(0);
  const reloadRef = useRef(reload);
  useEffect(() => { reloadRef.current = reload; }, [reload]);

  useEffect(() => {
    if (!id || !missing || !enabled) return;
    let cancelled = false;
    setFailure(null);
    fetchMessageBody(id).then(
      () => { if (!cancelled) reloadRef.current(id); },
      (err) => {
        if (!cancelled) setFailure({ id, error: describeError(err, { fallbackKey: "messageBody.failed" }) });
      },
    );
    return () => { cancelled = true; };
  }, [id, missing, enabled, attempt]);

  const error = missing && failure?.id === id ? failure.error : null;

  // After a failure the background download may still succeed.
  const failed = error !== null;
  useEffect(() => {
    if (!id || !failed) return;
    const unlisten = listen<{ message_ids?: string[] | null }>("mail:new", ({ payload }) => {
      if (payload?.message_ids?.includes(id)) reloadRef.current(id);
    });
    return () => { unlisten.then((fn) => fn(), () => undefined); };
  }, [id, failed]);

  const retry = useCallback(() => setAttempt((n) => n + 1), []);
  return { missing, error, retry };
}
