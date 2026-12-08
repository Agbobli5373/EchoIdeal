import { SettingsGroup } from "@/components";
import { UseSettingsReturn } from "@/types";
import { COPILOT_PROVIDER_ID } from "@/config";
import { stopCopilot } from "@/lib/functions/copilot.function";
import { CustomProviders } from "./CustomProvider";
import { CopilotRows } from "./CopilotRows";
import { ProviderRows } from "../ProviderRows";
import { defineSettings } from "@/lib/settings-index";

// Registered for settings search (see lib/settings-index).
defineSettings("/ai-and-speech", {
  "ai-provider": {
    title: "AI provider",
    keywords:
      "ai model llm openai anthropic claude gpt gemini groq nvidia nim copilot github",
  },
  "ai-key": {
    title: "API key",
    group: "AI provider",
    keywords: "api key token secret",
  },
  "ai-model": { title: "Model", group: "AI provider", keywords: "llm version" },
  "ai-copilot-cli": {
    title: "Copilot CLI",
    group: "AI provider",
    keywords: "github copilot cli login sign in",
  },
  "ai-credit-cap": {
    title: "Monthly credit cap",
    group: "AI provider",
    keywords: "copilot ai credits limit budget spending cost",
  },
  "ai-curl": {
    title: "Add a custom provider",
    group: "Custom AI providers",
    keywords: "curl custom endpoint api",
  },
});

export const AIProviders = (settings: UseSettingsReturn) => {
  const usingCopilot =
    settings.selectedAIProvider?.provider === COPILOT_PROVIDER_ID;

  const onSelect: UseSettingsReturn["onSetSelectedAIProvider"] = (next) => {
    // The Copilot CLI keeps running while it's the provider; stop it when it isn't.
    if (usingCopilot && next.provider !== COPILOT_PROVIDER_ID) {
      stopCopilot().catch(console.error);
    }
    settings.onSetSelectedAIProvider(next);
  };

  return (
    <SettingsGroup
      title="AI provider"
      more={{
        id: "ai-more",
        label: "Custom providers",
        children: <CustomProviders {...settings} />,
      }}
    >
      <ProviderRows
        idPrefix="ai"
        providerDesc="Writes Suggested Answers, summaries and Recaps."
        providers={settings.allAiProviders}
        selected={settings.selectedAIProvider}
        onSelect={onSelect}
        variables={settings.variables}
        suggestModels
      />
      {usingCopilot && (
        <CopilotRows
          selected={settings.selectedAIProvider}
          onSelect={onSelect}
        />
      )}
    </SettingsGroup>
  );
};
