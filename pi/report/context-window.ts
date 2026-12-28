// Context window by Claude model name, for a launcher that sets VULPINE_CONTEXT_WINDOW_TOKENS.

import * as Context from "effect/Context";
import * as Data from "effect/Data";
import * as Effect from "effect/Effect";
import * as Layer from "effect/Layer";
import * as Result from "effect/Result";
import * as Schema from "effect/Schema";

export const CONTEXT_WINDOW_ENV = "VULPINE_CONTEXT_WINDOW_TOKENS";
const M = 1_000_000;
const K200 = 200_000;

export class ContextWindowError extends Data.TaggedError("ContextWindowError")<{
  readonly code: "unknown_model";
  readonly model: string;
  readonly message: string;
}> {}

export const MODEL_CONTEXT_WINDOWS: Readonly<Record<string, number>> = Object.freeze({
  "opus[1m]": M,
  "sonnet[1m]": M,
  "claude-opus-4-6[1m]": M,
  "claude-opus-4-7[1m]": M,
  "claude-opus-4-8[1m]": M,
  "claude-opus-5[1m]": M,
  "claude-opus-5-5[1m]": M,
  "claude-sonnet-4-5[1m]": M,
  "claude-sonnet-4-6[1m]": M,
  "claude-sonnet-5[1m]": M,
  "claude-sonnet-5-5[1m]": M,
  "claude-haiku-5-5[1m]": M,
  "claude-fable-5": M,
  "claude-fable-5[1m]": M,
  "claude-fable-5-1": M,
  "claude-fable-5-1[1m]": M,
  "claude-haiku-4-5": K200,
  "claude-sonnet-4-5": K200,
  "claude-opus-4-5": K200,
  "claude-opus-4-1": K200,
});

export const ModelNameSchema = Schema.String.check(Schema.makeFilter((s) => s.trim().length > 0));
const decodeModelName = Schema.decodeUnknownResult(ModelNameSchema);

function lookupStaticModelWindow(model: string | null | undefined): number | null {
  const decoded = decodeModelName(model);
  if (Result.isFailure(decoded)) return null;
  const key = decoded.success.trim().toLowerCase();
  return Object.hasOwn(MODEL_CONTEXT_WINDOWS, key) ? MODEL_CONTEXT_WINDOWS[key]! : null;
}

export class ContextWindowCatalog extends Context.Service<
  ContextWindowCatalog,
  {
    readonly lookup: (model: string | null | undefined) => Effect.Effect<number | null>;
    readonly resolve: (model: string | null | undefined) => Effect.Effect<number, ContextWindowError>;
  }
>()("vulpine/vulpine-report/ContextWindowCatalog") {}

export const contextWindowCatalogLive: Layer.Layer<ContextWindowCatalog> = Layer.succeed(ContextWindowCatalog, {
  lookup: (model) => Effect.sync(() => lookupStaticModelWindow(model)),
  resolve: (model) =>
    Effect.gen(function* () {
      const tokens = lookupStaticModelWindow(model);
      if (tokens !== null) return tokens;
      return yield* Effect.fail(
        new ContextWindowError({
          code: "unknown_model",
          model: String(model ?? ""),
          message: `unknown context window for model: ${String(model ?? "")}`,
        }),
      );
    }),
});

export function modelContextWindowEffect(
  model: string | null | undefined,
): Effect.Effect<number | null, never, ContextWindowCatalog> {
  return Effect.gen(function* () {
    const catalog = yield* ContextWindowCatalog;
    return yield* catalog.lookup(model);
  });
}

export function resolveModelContextWindowEffect(
  model: string | null | undefined,
): Effect.Effect<number, ContextWindowError, ContextWindowCatalog> {
  return Effect.gen(function* () {
    const catalog = yield* ContextWindowCatalog;
    return yield* catalog.resolve(model);
  });
}

/** The window a model runs with, or null when the table does not know it. */
export function modelContextWindow(model: string | null | undefined): number | null {
  return Effect.runSync(modelContextWindowEffect(model).pipe(Effect.provide(contextWindowCatalogLive)));
}
