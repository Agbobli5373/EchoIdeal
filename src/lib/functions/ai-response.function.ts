import {
  buildDynamicMessages,
  deepVariableReplacer,
  extractVariables,
  getByPath,
  getStreamingContent,
} from "./common.function";
import {
  KnowledgeExcerpt,
  KnowledgeMode,
  Message,
  TYPE_PROVIDER,
} from "@/types";
import { fetch as tauriFetch } from "@tauri-apps/plugin-http";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import curl2Json from "@bany/curl-to-json";
import { shouldUseEchoIdealAPI } from "./echoideal.api";
import { CHUNK_POLL_INTERVAL_MS } from "../chat-constants";
import { getResponseSettings, RESPONSE_LENGTHS, LANGUAGES } from "@/lib";
import { MARKDOWN_FORMATTING_INSTRUCTIONS } from "@/config/constants";
import { COPILOT_PROVIDER_ID } from "@/config/ai-providers.constants";
import { COPILOT_ERROR_PREFIX, fetchCopilotResponse } from "./copilot.function";
import { getActiveKnowledgeDocuments } from "../database/knowledge.action";
import { buildKnowledgePrompt } from "../knowledge/grounding";
import { findKnowledgeExcerpts } from "../knowledge/search";
import { cleanAnswer } from "../meeting/answer";
import { currentDateLine } from "../current-date";

// fetchAIResponse reports request failures as text chunks rather than throwing.
const ERROR_CHUNK_PREFIXES = [
  "Network error during API request",
  "API request failed",
  "Failed to parse non-streaming response",
  "Streaming not supported",
  "Error reading stream",
  "EchoIdeal API Error",
  COPILOT_ERROR_PREFIX,
];

// Origins whose APIs don't allow requests from a web page (no CORS headers): the
// webview's fetch can't read their responses, so they go through Tauri's HTTP client.
const corsBlockedOrigins = new Set<string>();

/**
 * Sends a provider request with the webview's fetch, falling back to Tauri's HTTP
 * client (which sends from Rust, where CORS doesn't apply) when the webview reports a
 * network error. Some APIs, NVIDIA's among them, send no CORS headers, and the webview
 * then fails with only "Failed to fetch". Provider requests carry an Authorization or
 * JSON content-type header, so the webview asks permission (a CORS preflight) before
 * sending them: when that fails the request itself was never sent, and retrying it
 * doesn't send it twice.
 */
export async function fetchProvider(
  url: string,
  init: RequestInit
): Promise<Response> {
  let origin: string | undefined;
  try {
    origin = new URL(url).origin;
  } catch {
    // Not a full URL: let Tauri's client report it.
  }
  if (!origin?.startsWith("http") || corsBlockedOrigins.has(origin)) {
    return tauriFetch(url, init);
  }
  try {
    return await fetch(url, init);
  } catch (error) {
    if (
      init.signal?.aborted ||
      (error instanceof Error && error.name === "AbortError")
    ) {
      throw error;
    }
    const response = await tauriFetch(url, init);
    // It worked from Rust, so the webview was blocked: skip it next time.
    corsBlockedOrigins.add(origin);
    return response;
  }
}

export function isAIErrorText(text: string): boolean {
  return ERROR_CHUNK_PREFIXES.some((prefix) => text.startsWith(prefix));
}

// Searched Documents add the passages matching `query`, and only to answers:
// summaries have no single question to match.
async function buildKnowledgeSection(
  mode: KnowledgeMode,
  query: string,
  signal?: AbortSignal
): Promise<string> {
  if (mode === "none") return "";
  try {
    const active = await getActiveKnowledgeDocuments();
    const searched = active.filter((doc) => doc.is_searched);
    let excerpts: KnowledgeExcerpt[] = [];
    if (mode === "answer" && searched.length > 0) {
      try {
        excerpts = await findKnowledgeExcerpts(searched, query, signal);
      } catch (error) {
        if (signal?.aborted) throw error;
        console.error(
          "Failed to search Knowledge, answering without it:",
          error
        );
      }
    }
    return buildKnowledgePrompt(
      active.filter((doc) => !doc.is_searched),
      mode,
      excerpts
    );
  } catch (error) {
    if (signal?.aborted) return "";
    console.error("Failed to load Active Knowledge:", error);
    return "";
  }
}

function buildEnhancedSystemPrompt(
  baseSystemPrompt: string | undefined,
  knowledgeSection: string,
  meetingContext: string | undefined,
  webResults: string | undefined,
  applyResponseLength: boolean
): string {
  const responseSettings = getResponseSettings();
  const prompts: string[] = [];

  if (baseSystemPrompt) {
    prompts.push(baseSystemPrompt);
  }

  const lengthOption = RESPONSE_LENGTHS.find(
    (l) => l.id === responseSettings.responseLength
  );
  if (applyResponseLength && lengthOption?.prompt?.trim()) {
    prompts.push(lengthOption.prompt);
  }

  const languageOption = LANGUAGES.find(
    (l) => l.id === responseSettings.language
  );
  if (languageOption?.prompt?.trim()) {
    prompts.push(languageOption.prompt);
  }

  // Add markdown formatting instructions
  prompts.push(MARKDOWN_FORMATTING_INSTRUCTIONS);

  return [
    prompts.join(" "),
    currentDateLine(),
    knowledgeSection,
    meetingContext,
    webResults,
  ]
    .filter(Boolean)
    .join("\n\n");
}

// EchoIdeal AI streaming function
async function* fetchEchoIdealAIResponse(params: {
  systemPrompt?: string;
  userMessage: string;
  imagesBase64?: string[];
  history?: Message[];
  signal?: AbortSignal;
}): AsyncIterable<string> {
  try {
    const {
      systemPrompt,
      userMessage,
      imagesBase64 = [],
      history = [],
      signal,
    } = params;

    // Check if already aborted before starting
    if (signal?.aborted) {
      return;
    }

    let historyString: string | undefined;
    if (history.length > 0) {
      const formattedHistory = history.map((msg) => ({
        role: msg.role,
        content: [{ type: "text", text: msg.content }],
      }));
      historyString = JSON.stringify(formattedHistory);
    }

    // Handle images - can be string or array
    let imageBase64: any = undefined;
    if (imagesBase64.length > 0) {
      imageBase64 = imagesBase64.length === 1 ? imagesBase64[0] : imagesBase64;
    }

    // Set up streaming event listener
    let streamComplete = false;
    const streamChunks: string[] = [];

    const unlisten = await listen("chat_stream_chunk", (event) => {
      const chunk = event.payload as string;
      streamChunks.push(chunk);
    });

    const unlistenComplete = await listen("chat_stream_complete", () => {
      streamComplete = true;
    });

    try {
      // Check if aborted before starting invoke
      if (signal?.aborted) {
        unlisten();
        unlistenComplete();
        return;
      }

      // Start the streaming request using the new API response endpoint
      await invoke("chat_stream_response", {
        userMessage,
        systemPrompt,
        imageBase64,
        history: historyString,
      });

      // Yield chunks as they come in
      let lastIndex = 0;
      while (!streamComplete) {
        // Check if aborted during streaming
        if (signal?.aborted) {
          unlisten();
          unlistenComplete();
          return;
        }

        // Wait a bit for chunks to accumulate
        await new Promise((resolve) =>
          setTimeout(resolve, CHUNK_POLL_INTERVAL_MS)
        );

        // Check again after timeout
        if (signal?.aborted) {
          unlisten();
          unlistenComplete();
          return;
        }

        // Yield any new chunks
        for (let i = lastIndex; i < streamChunks.length; i++) {
          yield streamChunks[i];
        }
        lastIndex = streamChunks.length;
      }

      // Final abort check before yielding remaining chunks
      if (signal?.aborted) {
        unlisten();
        unlistenComplete();
        return;
      }

      // Yield any remaining chunks
      for (let i = lastIndex; i < streamChunks.length; i++) {
        yield streamChunks[i];
      }
    } finally {
      unlisten();
      unlistenComplete();
    }
  } catch (error) {
    const errorMessage = error instanceof Error ? error.message : String(error);
    yield `EchoIdeal API Error: ${errorMessage}`;
  }
}

export async function* fetchAIResponse(params: {
  provider: TYPE_PROVIDER | undefined;
  selectedProvider: {
    provider: string;
    variables: Record<string, string>;
  };
  systemPrompt?: string;
  // Oldest first, each answer directly after its question; every provider path sends it as-is.
  history?: Message[];
  userMessage: string;
  imagesBase64?: string[];
  signal?: AbortSignal;
  // "answer" (default) adds Active Knowledge with grounding rules; "background" adds it
  // without the Ungrounded marker (e.g. summaries); "none" leaves it out.
  knowledgeMode?: KnowledgeMode;
  // Meeting Memory and per-request Meeting rules, placed after Active Knowledge.
  meetingContext?: string;
  // Web Search results for this request (see lib/web-search), placed last.
  webResults?: string;
  // false for calls that write a document (summaries, Recaps) rather than an answer: the
  // user's response-length setting ("2-4 sentences") would cut them short.
  applyResponseLength?: boolean;
}): AsyncIterable<string> {
  try {
    const {
      provider,
      selectedProvider,
      systemPrompt,
      userMessage,
      imagesBase64 = [],
      signal,
      knowledgeMode = "answer",
      meetingContext,
      webResults,
      applyResponseLength = true,
    } = params;
    const history = (params.history ?? []).map((msg) =>
      typeof msg.content === "string"
        ? { ...msg, content: cleanAnswer(msg.content) }
        : msg
    );

    // Check if already aborted
    if (signal?.aborted) {
      return;
    }

    // The previous question helps a follow-up like "and the second one?" find its passages.
    const previousQuestion = [...history]
      .reverse()
      .find((msg) => msg.role === "user" && typeof msg.content === "string");
    const knowledgeQuery = [previousQuestion?.content, userMessage]
      .filter(Boolean)
      .join("\n");
    const enhancedSystemPrompt = buildEnhancedSystemPrompt(
      systemPrompt,
      await buildKnowledgeSection(knowledgeMode, knowledgeQuery, signal),
      meetingContext,
      webResults,
      applyResponseLength
    );
    if (signal?.aborted) {
      return;
    }

    // Check if we should use EchoIdeal API instead
    const useEchoIdealAPI = await shouldUseEchoIdealAPI();
    if (useEchoIdealAPI) {
      yield* fetchEchoIdealAIResponse({
        systemPrompt: enhancedSystemPrompt,
        userMessage,
        imagesBase64,
        history,
        signal,
      });
      return;
    }
    if (!provider) {
      throw new Error(`Provider not provided`);
    }
    if (!selectedProvider) {
      throw new Error(`Selected provider not provided`);
    }

    if (provider.id === COPILOT_PROVIDER_ID) {
      yield* fetchCopilotResponse({
        variables: selectedProvider.variables ?? {},
        systemPrompt: enhancedSystemPrompt,
        history,
        userMessage,
        imagesBase64,
        signal,
      });
      return;
    }

    let curlJson;
    try {
      curlJson = curl2Json(provider.curl);
    } catch (error) {
      throw new Error(
        `Failed to parse curl: ${
          error instanceof Error ? error.message : "Unknown error"
        }`
      );
    }

    const extractedVariables = extractVariables(provider.curl);
    const requiredVars = extractedVariables.filter(
      ({ key }) => key !== "SYSTEM_PROMPT" && key !== "TEXT" && key !== "IMAGE"
    );
    for (const { key } of requiredVars) {
      if (
        !selectedProvider.variables?.[key] ||
        selectedProvider.variables[key].trim() === ""
      ) {
        throw new Error(
          `Missing required variable: ${key}. Please configure it in settings.`
        );
      }
    }

    if (!userMessage) {
      throw new Error("User message is required");
    }
    if (imagesBase64.length > 0 && !provider.curl.includes("{{IMAGE}}")) {
      throw new Error(
        `Provider ${provider?.id ?? "unknown"} does not support image input`
      );
    }

    let bodyObj: any = curlJson.data
      ? JSON.parse(JSON.stringify(curlJson.data))
      : {};
    const messagesKey = Object.keys(bodyObj).find((key) =>
      ["messages", "contents", "conversation", "history"].includes(key)
    );

    if (messagesKey && Array.isArray(bodyObj[messagesKey])) {
      const finalMessages = buildDynamicMessages(
        bodyObj[messagesKey],
        history,
        userMessage,
        imagesBase64
      );
      bodyObj[messagesKey] = finalMessages;
    }

    const allVariables = {
      ...Object.fromEntries(
        Object.entries(selectedProvider.variables).map(([key, value]) => [
          key.toUpperCase(),
          value,
        ])
      ),
      SYSTEM_PROMPT: enhancedSystemPrompt || "",
    };

    bodyObj = deepVariableReplacer(bodyObj, allVariables);
    let url = deepVariableReplacer(curlJson.url || "", allVariables);

    const headers = deepVariableReplacer(curlJson.header || {}, allVariables);
    headers["Content-Type"] = "application/json";

    if (provider?.streaming) {
      if (typeof bodyObj === "object" && bodyObj !== null) {
        const streamKey = Object.keys(bodyObj).find(
          (k) => k.toLowerCase() === "stream"
        );
        if (streamKey) {
          bodyObj[streamKey] = true;
        } else {
          bodyObj.stream = true;
        }
      }
    }

    let response;
    try {
      response = await fetchProvider(url, {
        method: curlJson.method || "POST",
        headers,
        body: curlJson.method === "GET" ? undefined : JSON.stringify(bodyObj),
        signal,
      });
    } catch (fetchError) {
      // Check if aborted
      if (
        signal?.aborted ||
        (fetchError instanceof Error && fetchError.name === "AbortError")
      ) {
        return; // Silently return on abort
      }
      yield `Network error during API request: ${
        fetchError instanceof Error ? fetchError.message : "Unknown error"
      }`;
      return;
    }

    if (!response.ok) {
      let errorText = "";
      try {
        errorText = await response.text();
      } catch {}
      yield `API request failed: ${response.status} ${response.statusText}${
        errorText ? ` - ${errorText}` : ""
      }`;
      return;
    }

    if (!provider?.streaming) {
      let json;
      try {
        json = await response.json();
      } catch (parseError) {
        yield `Failed to parse non-streaming response: ${
          parseError instanceof Error ? parseError.message : "Unknown error"
        }`;
        return;
      }
      const content =
        getByPath(json, provider?.responseContentPath || "") || "";
      yield content;
      return;
    }

    if (!response.body) {
      yield "Streaming not supported or response body missing";
      return;
    }

    const reader = response.body.getReader();
    const decoder = new TextDecoder();
    let buffer = "";

    while (true) {
      // Check if aborted
      if (signal?.aborted) {
        reader.cancel();
        return;
      }

      let readResult;
      try {
        readResult = await reader.read();
      } catch (readError) {
        // Check if aborted
        if (
          signal?.aborted ||
          (readError instanceof Error && readError.name === "AbortError")
        ) {
          return; // Silently return on abort
        }
        yield `Error reading stream: ${
          readError instanceof Error ? readError.message : "Unknown error"
        }`;
        return;
      }
      const { done, value } = readResult;
      if (done) break;

      // Check if aborted before processing
      if (signal?.aborted) {
        reader.cancel();
        return;
      }

      buffer += decoder.decode(value, { stream: true });

      const lines = buffer.split("\n");
      buffer = lines.pop() || "";
      for (const line of lines) {
        if (line.startsWith("data:")) {
          const trimmed = line.substring(5).trim();
          if (!trimmed || trimmed === "[DONE]") continue;
          try {
            const parsed = JSON.parse(trimmed);
            const delta = getStreamingContent(
              parsed,
              provider?.responseContentPath || ""
            );
            if (delta) {
              yield delta;
            }
          } catch (e) {
            // Ignore parsing errors for partial JSON chunks
          }
        }
      }
    }
  } catch (error) {
    throw new Error(
      `Error in fetchAIResponse: ${
        error instanceof Error ? error.message : "Unknown error"
      }`
    );
  }
}
