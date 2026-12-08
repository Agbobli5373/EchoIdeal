import { STORAGE_KEYS } from "@/config";
import { safeLocalStorage } from "./helper";

/**
 * The values (API key, model…) last used with each provider, so switching to
 * another provider and back brings them back instead of starting empty.
 * Stored on this device only, like the selected provider itself.
 */
export type ProviderKind = "ai" | "stt";

type ProviderMemory = Record<string, Record<string, string>>;

const storageKey = (kind: ProviderKind) =>
  kind === "ai"
    ? STORAGE_KEYS.AI_PROVIDER_MEMORY
    : STORAGE_KEYS.STT_PROVIDER_MEMORY;

const read = (kind: ProviderKind): ProviderMemory => {
  try {
    const parsed = JSON.parse(safeLocalStorage.getItem(storageKey(kind)) || "{}");
    return parsed && typeof parsed === "object" && !Array.isArray(parsed)
      ? parsed
      : {};
  } catch {
    return {};
  }
};

/** The values last used with `provider`, or an empty object. */
export function recallProviderVariables(
  kind: ProviderKind,
  provider: string
): Record<string, string> {
  const saved = read(kind)[provider];
  return saved && typeof saved === "object" ? { ...saved } : {};
}

/** Saves `variables` as the values to bring back for `provider`. */
export function rememberProviderVariables(
  kind: ProviderKind,
  provider: string,
  variables: Record<string, string>
): void {
  if (!provider) return;
  const memory = read(kind);
  memory[provider] = { ...variables };
  safeLocalStorage.setItem(storageKey(kind), JSON.stringify(memory));
}

/** Drops what was saved for `provider`, e.g. when a custom provider is deleted. */
export function forgetProviderVariables(
  kind: ProviderKind,
  provider: string
): void {
  const memory = read(kind);
  if (!(provider in memory)) return;
  delete memory[provider];
  safeLocalStorage.setItem(storageKey(kind), JSON.stringify(memory));
}
