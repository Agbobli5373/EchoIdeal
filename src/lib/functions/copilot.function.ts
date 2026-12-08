import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Message } from "@/types";

// GitHub Copilot as an AI provider: requests run on the user's own Copilot CLI and
// sign-in, through src-tauri/src/copilot.rs, instead of an HTTP API.

export const COPILOT_ERROR_PREFIX = "Copilot error";

export type CopilotStatus = {
  installed: boolean;
  path?: string;
  version?: string;
  error?: string;
};

export type CopilotModel = {
  id: string;
  name: string;
  description?: string;
  /** Cost relative to the base rate, as Copilot reports it ("1x", "15x"). */
  usage?: string;
};

type StreamChunk = {
  requestId: string;
  text?: string;
  done?: boolean;
  error?: string;
};

const blankToNull = (value?: string) => value?.trim() || null;

export function getCopilotStatus(cliPath?: string): Promise<CopilotStatus> {
  return invoke<CopilotStatus>("copilot_status", {
    cliPath: blankToNull(cliPath),
  });
}

export function getCopilotModels(
  cliPath?: string,
  model?: string
): Promise<{ models: CopilotModel[]; current?: string }> {
  return invoke("copilot_models", {
    cliPath: blankToNull(cliPath),
    model: blankToNull(model),
  });
}

/** Stops the Copilot CLI EchoIdeal started, e.g. when another provider is chosen. */
export function stopCopilot(): Promise<void> {
  return invoke("copilot_stop");
}

const messageText = (content: Message["content"]): string =>
  typeof content === "string"
    ? content
    : content
        .map((part) => part.text ?? "")
        .filter(Boolean)
        .join("\n");

/**
 * Streams Copilot's answer. Like fetchAIResponse, failures arrive as one text chunk
 * starting with COPILOT_ERROR_PREFIX rather than as a thrown error.
 */
export async function* fetchCopilotResponse(params: {
  variables: Record<string, string>;
  systemPrompt: string;
  history: Message[];
  userMessage: string;
  imagesBase64: string[];
  signal?: AbortSignal;
}): AsyncIterable<string> {
  const { variables, systemPrompt, history, userMessage, imagesBase64, signal } =
    params;
  if (signal?.aborted) return;

  const requestId = crypto.randomUUID();
  const queue: string[] = [];
  let finished = false;
  let error: string | undefined;
  let wake: (() => void) | undefined;
  const notify = () => {
    wake?.();
    wake = undefined;
  };

  const unlisten = await listen<StreamChunk>("copilot_stream_chunk", (event) => {
    const chunk = event.payload;
    if (chunk.requestId !== requestId) return;
    if (chunk.text) queue.push(chunk.text);
    if (chunk.done) {
      finished = true;
      error = chunk.error;
    }
    notify();
  });
  const onAbort = () => {
    invoke("copilot_cancel", { requestId }).catch(() => {});
    notify();
  };
  signal?.addEventListener("abort", onAbort);

  try {
    invoke("copilot_prompt", {
      requestId,
      cliPath: blankToNull(variables.cli_path),
      model: blankToNull(variables.model),
      systemPrompt,
      userMessage,
      history: history
        .filter((m) => m.role === "user" || m.role === "assistant")
        .map((m) => ({ role: m.role, content: messageText(m.content) })),
      images: imagesBase64,
    }).catch((e) => {
      // The backend ends every request with a done event; this covers a call that
      // never reached it.
      if (!finished) {
        finished = true;
        error = String(e);
        notify();
      }
    });

    while (true) {
      if (signal?.aborted) return;
      if (queue.length > 0) {
        yield queue.shift()!;
        continue;
      }
      if (finished) break;
      await new Promise<void>((resolve) => (wake = resolve));
    }
    if (error && !signal?.aborted) {
      yield `${COPILOT_ERROR_PREFIX}: ${error}`;
    }
  } finally {
    unlisten();
    signal?.removeEventListener("abort", onAbort);
  }
}
