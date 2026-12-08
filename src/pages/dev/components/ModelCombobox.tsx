import { useEffect, useMemo, useRef, useState } from "react";
import { ChevronsUpDownIcon, Loader2, RefreshCwIcon } from "lucide-react";
import { Input, Popover, PopoverAnchor, PopoverContent } from "@/components";
import { cn } from "@/lib/utils";
import { TYPE_PROVIDER } from "@/types";
import {
  listProviderModels,
  ModelListResult,
} from "@/lib/functions/provider-models.function";

// Enough to scroll through; typing narrows a longer list.
const MAX_SHOWN = 200;

/**
 * The Model field: type any model id, or pick one from the list the provider
 * offers. The list loads the first time the field opens and narrows as you type.
 */
export const ModelCombobox = ({
  provider,
  variables,
  value,
  onChange,
  className,
}: {
  provider: TYPE_PROVIDER;
  variables: Record<string, string>;
  value: string;
  onChange: (value: string) => void;
  className?: string;
}) => {
  const [open, setOpen] = useState(false);
  // What's been typed since the list opened: the list shows everything until then.
  const [query, setQuery] = useState<string | null>(null);
  const [result, setResult] = useState<ModelListResult | null>(null);
  const [loading, setLoading] = useState(false);
  const [highlight, setHighlight] = useState(0);
  const inputRef = useRef<HTMLInputElement>(null);
  const listRef = useRef<HTMLDivElement>(null);

  const apiKey = variables.api_key ?? "";
  const load = (refresh = false) => {
    setLoading(true);
    listProviderModels(provider, variables, refresh)
      .then(setResult)
      .finally(() => setLoading(false));
  };

  // A different provider or key may list different models.
  useEffect(() => {
    setResult(null);
  }, [provider.id, apiKey]);

  useEffect(() => {
    if (open && !result && !loading) load();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [open, result]);

  const models = result?.ok ? result.models : [];
  const shown = useMemo(() => {
    const q = query?.trim().toLowerCase();
    const matches = q ? models.filter((m) => m.toLowerCase().includes(q)) : models;
    return matches.slice(0, MAX_SHOWN);
  }, [models, query]);

  useEffect(() => setHighlight(0), [query, open]);
  useEffect(() => {
    listRef.current
      ?.querySelector<HTMLElement>(`[data-index="${highlight}"]`)
      ?.scrollIntoView({ block: "nearest" });
  }, [highlight]);

  const pick = (model: string) => {
    onChange(model);
    setOpen(false);
    setQuery(null);
  };

  const onKeyDown = (e: React.KeyboardEvent<HTMLInputElement>) => {
    if (e.key === "ArrowDown" || e.key === "ArrowUp") {
      e.preventDefault();
      if (!open) {
        setOpen(true);
        return;
      }
      const step = e.key === "ArrowDown" ? 1 : -1;
      setHighlight((h) => Math.max(0, Math.min(shown.length - 1, h + step)));
    } else if (e.key === "Enter" && open && shown[highlight]) {
      e.preventDefault();
      pick(shown[highlight]);
    } else if (e.key === "Escape" && open) {
      e.preventDefault();
      setOpen(false);
    }
  };

  const status = loading
    ? null
    : result && !result.ok
      ? result.reason
      : query?.trim() && shown.length === 0
        ? `No listed model matches. “${query.trim()}” will be used as typed.`
        : null;

  return (
    <Popover
      open={open}
      onOpenChange={(next) => {
        setOpen(next);
        if (!next) setQuery(null);
      }}
    >
      <PopoverAnchor asChild>
        <div className={cn("relative", className)}>
          <Input
            ref={inputRef}
            className="h-8 w-full pr-8"
            placeholder="Type or choose a model"
            aria-label="Model"
            role="combobox"
            aria-expanded={open}
            aria-autocomplete="list"
            value={value}
            onChange={(e) => {
              onChange(e.target.value);
              setQuery(e.target.value);
              setOpen(true);
            }}
            onFocus={() => setOpen(true)}
            onClick={() => setOpen(true)}
            onKeyDown={onKeyDown}
          />
          <button
            type="button"
            tabIndex={-1}
            className="absolute inset-y-0 right-0 flex w-8 items-center justify-center text-muted-foreground hover:text-foreground"
            aria-label={open ? "Hide models" : "Show models"}
            onMouseDown={(e) => e.preventDefault()}
            onClick={() => {
              setOpen((o) => !o);
              inputRef.current?.focus();
            }}
          >
            <ChevronsUpDownIcon className="size-3.5" />
          </button>
        </div>
      </PopoverAnchor>
      <PopoverContent
        align="end"
        className="w-[var(--radix-popover-trigger-width)] min-w-60 p-1"
        onOpenAutoFocus={(e) => e.preventDefault()}
        onInteractOutside={(e) => {
          // Clicks in the field itself keep the list open.
          if (inputRef.current?.parentElement?.contains(e.target as Node)) {
            e.preventDefault();
          }
        }}
      >
        <div
          ref={listRef}
          role="listbox"
          aria-label="Models"
          className="max-h-64 overflow-y-auto"
        >
          {loading && (
            <div className="flex items-center gap-2 px-2 py-1.5 text-xs text-muted-foreground">
              <Loader2 className="size-3.5 animate-spin" /> Loading models…
            </div>
          )}
          {shown.map((model, index) => (
            <div
              key={model}
              role="option"
              data-index={index}
              aria-selected={index === highlight}
              className={cn(
                "cursor-pointer truncate rounded-sm px-2 py-1.5 font-mono text-xs",
                index === highlight && "bg-accent text-accent-foreground",
                model === value && "font-semibold"
              )}
              title={model}
              onMouseEnter={() => setHighlight(index)}
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => pick(model)}
            >
              {model}
            </div>
          ))}
        </div>
        {status && (
          <p className="px-2 py-1.5 text-xs text-muted-foreground">{status}</p>
        )}
        {!loading && (
          <div className="mt-1 flex items-center justify-between border-t border-border/60 px-2 pt-1.5 text-[11px] text-muted-foreground">
            <span>
              {result?.ok
                ? `${models.length} model${models.length === 1 ? "" : "s"}${
                    models.length > shown.length ? `, ${shown.length} shown` : ""
                  }`
                : "Type any model id"}
            </span>
            <button
              type="button"
              className="flex items-center gap-1 hover:text-foreground"
              onMouseDown={(e) => e.preventDefault()}
              onClick={() => load(true)}
            >
              <RefreshCwIcon className="size-3" /> Reload
            </button>
          </div>
        )}
      </PopoverContent>
    </Popover>
  );
};
