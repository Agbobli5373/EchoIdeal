import { useCallback, useEffect, useState } from "react";
import { RefreshCwIcon } from "lucide-react";
import { Button, Input, Selection, SettingsRow } from "@/components";
import {
  CopilotModel,
  CopilotStatus,
  CopilotUsage,
  getCopilotModels,
  getCopilotStatus,
  getCopilotUsage,
  parseCreditCap,
} from "@/lib/functions/copilot.function";

const formatCredits = (credits: number) =>
  credits.toLocaleString(undefined, { maximumFractionDigits: 2 });

// "AI credits used this month: 12.4 of 500, over 35 answers (about US$0.12)."
function usageText(usage: CopilotUsage | null, capText: string): string {
  let cap: number | null = null;
  try {
    cap = parseCreditCap(capText);
  } catch {
    return "Enter a number of AI credits (1 credit is US$0.01), or leave it empty for no cap.";
  }
  const capPart = cap
    ? " Once the cap is reached, the answer that crosses it finishes and the next one is refused until next month."
    : " Leave it empty for no cap.";
  if (!usage) return `Copilot’s spending through EchoIdeal, counted per calendar month.${capPart}`;
  const used = `${formatCredits(usage.credits)}${cap ? ` of ${formatCredits(cap)}` : ""}`;
  const answers = usage.answers === 1 ? "1 answer" : `${usage.answers} answers`;
  const dollars = (usage.credits / 100).toLocaleString(undefined, {
    style: "currency",
    currency: "USD",
    maximumFractionDigits: 2,
  });
  return `Used this month: ${used} AI credits over ${answers} (about ${dollars}).${capPart}`;
}

type SelectedProvider = {
  provider: string;
  variables: Record<string, string>;
};

// Copilot's own choice of model; the backend starts the CLI without --model.
const DEFAULT_MODEL = "auto";

/**
 * The rows for the GitHub Copilot provider: whether the CLI is installed, which
 * model to use, a monthly AI credit cap, and where the CLI is if EchoIdeal can't
 * find it. Nothing here sends a prompt, so loading the models costs no credits.
 */
export const CopilotRows = ({
  selected,
  onSelect,
}: {
  selected: SelectedProvider;
  onSelect: (selected: SelectedProvider) => void;
}) => {
  const cliPath = selected.variables?.cli_path ?? "";
  const model = selected.variables?.model || DEFAULT_MODEL;
  const [status, setStatus] = useState<CopilotStatus | null>(null);
  const [models, setModels] = useState<CopilotModel[]>([]);
  const [modelsError, setModelsError] = useState<string | null>(null);
  const [loading, setLoading] = useState(false);
  const [usage, setUsage] = useState<CopilotUsage | null>(null);
  const creditCap = selected.variables?.credit_cap ?? "";

  const loadUsage = useCallback(() => {
    getCopilotUsage().then(setUsage).catch(console.error);
  }, []);
  useEffect(loadUsage, [loadUsage]);

  const setValue = (key: string, value: string) =>
    onSelect({ ...selected, variables: { ...selected.variables, [key]: value } });

  const refresh = useCallback(async () => {
    setLoading(true);
    setModelsError(null);
    try {
      const next = await getCopilotStatus(cliPath);
      setStatus(next);
      if (next.installed) {
        const list = await getCopilotModels(cliPath, model);
        setModels(list.models);
      } else {
        setModels([]);
      }
    } catch (error) {
      setModelsError(String(error));
    } finally {
      setLoading(false);
    }
    // Starting the CLI is slow: only re-check when its path changes, not the model.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [cliPath]);

  useEffect(() => {
    const timer = setTimeout(refresh, 400);
    return () => clearTimeout(timer);
  }, [refresh]);

  const options = [
    ...(models.some((m) => m.id === DEFAULT_MODEL)
      ? []
      : [{ label: "Copilot’s default", value: DEFAULT_MODEL }]),
    ...models.map((m) => ({
      label: m.usage ? `${m.name} · ${m.usage}` : m.name,
      value: m.id,
    })),
  ];
  if (!options.some((o) => o.value === model)) {
    options.push({ label: model, value: model });
  }

  const statusDesc = !status
    ? "Checking…"
    : status.installed
      ? `Version ${status.version ?? "unknown"} at ${status.path}. Answers use your Copilot plan and sign-in (\`copilot login\`), and each one costs Copilot AI credits.`
      : status.error;

  return (
    <>
      <SettingsRow
        id="ai-copilot-cli"
        title="Copilot CLI"
        desc={
          <>
            {statusDesc}
            {modelsError && (
              <span className="mt-0.5 block text-destructive">{modelsError}</span>
            )}
          </>
        }
        control={
          <Button
            size="icon"
            variant="ghost"
            className="size-8 text-muted-foreground"
            onClick={() => {
              refresh();
              loadUsage();
            }}
            disabled={loading}
            title="Check again"
            aria-label="Check the Copilot CLI again"
          >
            <RefreshCwIcon className={`size-3.5 ${loading ? "animate-spin" : ""}`} />
          </Button>
        }
      />

      <SettingsRow
        id="ai-model"
        title="Model"
        desc="Costs are relative to Copilot’s base rate. For screenshots, pick a model that reads images: Copilot’s default may choose one that doesn’t. Copilot runs with no tools, so it only answers."
        control={
          <Selection
            selected={model}
            options={options}
            isLoading={loading && models.length === 0}
            disabled={!status?.installed}
            placeholder="Choose a model"
            onChange={(value) => setValue("model", value)}
            size="sm"
            className="w-60"
          />
        }
      />

      <SettingsRow
        id="ai-credit-cap"
        title="Monthly credit cap"
        desc={usageText(usage, creditCap)}
        control={
          <Input
            className="h-8 w-60"
            inputMode="decimal"
            placeholder="No cap"
            aria-label="Monthly AI credit cap"
            value={creditCap}
            onChange={(e) => setValue("credit_cap", e.target.value)}
          />
        }
      />

      <SettingsRow
        id="ai-cli-path"
        title="CLI path"
        desc="Only needed if EchoIdeal can’t find the Copilot CLI on its own."
        control={
          <Input
            className="h-8 w-60"
            placeholder="Found automatically"
            aria-label="Copilot CLI path"
            value={cliPath}
            onChange={(e) => setValue("cli_path", e.target.value)}
          />
        }
      />
    </>
  );
};
