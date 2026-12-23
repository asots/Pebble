import { RefreshCw } from "lucide-react";
import { useTranslation } from "react-i18next";
import type { DescribedError } from "@/lib/extractErrorMessage";
import Button from "./ui/Button";
import "./message-reader.css";

interface Props {
  error: DescribedError | null;
  onRetry: () => void;
}

/** Takes the place of a message's content until it is downloaded. */
export default function MissingBody({ error, onRetry }: Props) {
  const { t } = useTranslation();
  if (!error) {
    return (
      <div role="status" aria-busy="true" className="reader-body__status">
        {t("messageBody.loading", "Downloading message…")}
      </div>
    );
  }
  return (
    <div role="alert" className="reader-body__status reader-body__missing">
      <p>{t("messageBody.failed", "This message's content couldn't be downloaded.")}</p>
      <p title={error.detail || undefined}>{error.title}</p>
      <Button size="sm" icon={<RefreshCw size={14} />} onClick={onRetry}>
        {t("messageBody.retry", "Try again")}
      </Button>
    </div>
  );
}
