import { fetchMessageBody, getMessage } from "@/lib/api";
import type { Message } from "@/lib/api";

/** The message is only listed so far; its empty body is not what it says. */
export function isBodyMissing(message: Pick<Message, "body_state"> | null | undefined): boolean {
  return message?.body_state === "header_only" || message?.body_state === "failed";
}

/** The message with its content, downloaded first when necessary. */
export async function ensureMessageBody(message: Message): Promise<Message> {
  if (!isBodyMissing(message)) return message;
  await fetchMessageBody(message.id);
  const full = await getMessage(message.id);
  if (!full || isBodyMissing(full)) throw new Error("The message could not be downloaded");
  return full;
}
