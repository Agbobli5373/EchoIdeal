import curl2Json from "@bany/curl-to-json";
import { TYPE_PROVIDER } from "@/types";
import { fetchProvider } from "./ai-response.function";

// The models an AI provider offers, read from the list endpoint next to its chat
// endpoint, for the Model field's suggestions. Typing any model id still works.

export type ModelListResult =
  | { ok: true; models: string[] }
  | { ok: false; reason: string };

/**
 * Where a chat endpoint's model list lives: OpenAI-style APIs (OpenAI, Grok, Gemini's
 * OpenAI API, Mistral, Groq, OpenRouter, NVIDIA, Ollama…) put it at …/models beside
 * …/chat/completions; Anthropic at /v1/models; Cohere at /v1/models.
 */
export function modelsUrlFor(chatUrl: string): string | null {
  let url: URL;
  try {
    url = new URL(chatUrl.trim());
  } catch {
    return null;
  }
  const path = url.pathname.replace(/\/+$/, "");
  if (path.endsWith("/chat/completions")) {
    url.pathname = path.slice(0, -"/chat/completions".length) + "/models";
  } else if (url.hostname === "api.anthropic.com" && path.endsWith("/messages")) {
    url.pathname = path.slice(0, -"/messages".length) + "/models";
  } else if (/(^|\.)cohere\.(ai|com)$/.test(url.hostname) && path.endsWith("/chat")) {
    url.pathname = "/v1/models";
    url.search = "?endpoint=chat&page_size=1000";
    return url.toString();
  } else {
    return null;
  }
  url.search = "";
  return url.toString();
}

/** Model ids from a list response: `data[].id` (OpenAI, Anthropic) or `models[].id|name` (Cohere, Gemini). */
export function parseModelList(json: unknown): string[] {
  const body = json as { data?: unknown; models?: unknown };
  const items = Array.isArray(body?.data)
    ? body.data
    : Array.isArray(body?.models)
      ? body.models
      : Array.isArray(json)
        ? json
        : [];
  const ids = items
    .map((item: any) =>
      typeof item === "string" ? item : (item?.id ?? item?.name ?? item?.model)
    )
    .filter((id: unknown): id is string => typeof id === "string" && id.trim() !== "")
    // Gemini lists "models/gemini-…"; its chat API takes the bare id.
    .map((id: string) => id.replace(/^models\//, ""));
  return [...new Set<string>(ids)].sort((a, b) => a.localeCompare(b));
}

/**
 * The provider's request headers with its saved values filled in. A header whose
 * value needs a value that isn't set yet (an empty API key) is left out, so public
 * lists like OpenRouter's and NVIDIA's still load before a key is added.
 */
function headersFor(
  header: Record<string, string> | undefined,
  variables: Record<string, string>
): { headers: Record<string, string>; leftOut: boolean } {
  const values = Object.fromEntries(
    Object.entries(variables).map(([k, v]) => [k.toUpperCase(), v?.trim() ?? ""])
  );
  const headers: Record<string, string> = {};
  let leftOut = false;
  for (const [name, raw] of Object.entries(header ?? {})) {
    if (name.toLowerCase() === "content-type") continue;
    let missing = false;
    const value = String(raw).replace(/\{\{([A-Z_]+)\}\}/g, (_, key: string) => {
      const filled = values[key];
      if (!filled) missing = true;
      return filled ?? "";
    });
    if (missing) leftOut = true;
    else headers[name] = value;
  }
  return { headers, leftOut };
}

const KEY_NEEDED = "Add a valid API key to load its models.";

const cache = new Map<string, Promise<ModelListResult>>();

/**
 * Lists the models a provider offers. Results are kept for the session per provider,
 * endpoint and key; `refresh` fetches again.
 */
export function listProviderModels(
  provider: TYPE_PROVIDER,
  variables: Record<string, string>,
  refresh = false
): Promise<ModelListResult> {
  let curl: { url?: string; header?: Record<string, string> };
  try {
    curl = curl2Json(provider.curl);
  } catch {
    return Promise.resolve({ ok: false, reason: "Its request can't be read." });
  }
  const values = Object.fromEntries(
    Object.entries(variables).map(([k, v]) => [k.toUpperCase(), v ?? ""])
  );
  const chatUrl = (curl.url ?? "").replace(
    /\{\{([A-Z_]+)\}\}/g,
    (_, key: string) => values[key] ?? ""
  );
  const url = modelsUrlFor(chatUrl);
  if (!url) {
    return Promise.resolve({
      ok: false,
      reason: "This provider has no model list EchoIdeal knows how to read.",
    });
  }
  const { headers, leftOut } = headersFor(curl.header, variables);
  const key = JSON.stringify([provider.id, url, headers]);
  if (!refresh && cache.has(key)) return cache.get(key)!;

  const result = (async (): Promise<ModelListResult> => {
    let response: Response;
    try {
      response = await fetchProvider(url, { method: "GET", headers });
    } catch (error) {
      return {
        ok: false,
        reason: `Couldn't reach ${new URL(url).host}: ${
          error instanceof Error ? error.message : error
        }`,
      };
    }
    if (!response.ok) {
      // Most APIs answer 401 or 403 without a valid key; Gemini's answers 404
      // with no key and 400 "Please pass a valid API key" with a wrong one.
      const body = await response.text().catch(() => "");
      const keyProblem =
        response.status === 401 ||
        response.status === 403 ||
        leftOut ||
        (response.status === 400 && /api[ _-]?key/i.test(body));
      return {
        ok: false,
        reason: keyProblem
          ? KEY_NEEDED
          : `Its model list isn't available (${response.status}).`,
      };
    }
    try {
      const models = parseModelList(await response.json());
      return models.length > 0
        ? { ok: true, models }
        : { ok: false, reason: "It listed no models." };
    } catch {
      return { ok: false, reason: "Its model list couldn't be read." };
    }
  })();
  cache.set(key, result);
  // Don't keep failures: a key or connection fixed later should load.
  result.then((r) => {
    if (!r.ok) cache.delete(key);
  });
  return result;
}
