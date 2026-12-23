import { useEffect } from "react";
import { setHeaderFirstSync } from "@/lib/api";
import { useUIStore } from "@/stores/ui.store";

/** Tell the backend about the experimental header-first setting. */
export function useHeaderFirstSync() {
  const enabled = useUIStore((s) => s.headerFirstSync);
  useEffect(() => {
    setHeaderFirstSync(enabled).catch((err) =>
      console.warn("Failed to sync the header-first preference to backend", err),
    );
  }, [enabled]);
}
