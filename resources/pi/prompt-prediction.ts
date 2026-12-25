/**
 * Next-prompt predictions for Pi.
 *
 * Claude and Codex can sample the user's likely next message from a settled
 * conversation; Pi has no such request, and forking the session for one would
 * switch the active session on disk. This extension samples beside the session
 * instead: it repeats the last request's messages, adds the reply and Raku's
 * instruction, and asks the session's current model once. Nothing is added to
 * the conversation, and a tool call in the answer is discarded, never run.
 *
 * Raku asks through a command, because RPC has no custom requests:
 *
 *   /raku-predict-next {"token": 3, "prompt": "Predict ..."}
 *   /raku-predict-next                                          (cancel)
 *
 * and reads the answer from the reserved `raku:prompt_prediction` status key,
 * which it never shows. Every request gets one answer, with a null text when
 * there is no prediction, because Raku holds a sampling slot until it arrives.
 * `crates/raku-core/src/driver/pi.rs` owns both names, hides the command from
 * the slash menu, and filters the text.
 *
 * Predictions are best-effort and silent. Nothing here writes to stderr,
 * because Raku surfaces stderr lines that mention errors.
 */
import { convertToLlm, type ExtensionAPI, type ExtensionContext } from "@earendil-works/pi-coding-agent";

// Keep in sync with PI_PREDICTION_* in crates/raku-core/src/driver/pi.rs.
const COMMAND = "raku-predict-next";
const STATUS_KEY = "raku:prompt_prediction";

const TIMEOUT_MS = 20_000;

type Transcript = Parameters<typeof convertToLlm>[0];

export default function (pi: ExtensionAPI) {
  // The last request exactly as it was sent, after every other extension's
  // `context` changes. Reusing it keeps the provider's cached prefix and
  // whatever those extensions removed stays removed.
  let request: Transcript | undefined;
  let reply: Transcript[number] | undefined;
  let running: AbortController | undefined;

  const cancel = () => {
    running?.abort();
    running = undefined;
  };
  const reset = () => {
    cancel();
    request = undefined;
    reply = undefined;
  };

  pi.on("agent_start", reset);
  pi.on("session_shutdown", reset);
  // The conversation no longer ends where the captured request did.
  pi.on("session_compact", reset);
  pi.on("session_tree", reset);

  pi.on("context_with_system", (event) => {
    request = event.messages;
    reply = undefined;
  });
  pi.on("message_end", (event) => {
    if (event.message.role !== "assistant") return;
    // A reply cut short by an error, or ending in a tool call whose result is
    // not captured here, cannot be followed by a user message.
    reply = event.message.stopReason === "stop" ? event.message : undefined;
  });

  pi.registerCommand(COMMAND, {
    description: "Used by Raku to predict the next prompt",
    handler: async (args, ctx) => {
      cancel();
      if (!args.trim()) return;
      const asked = parseRequest(args);
      if (!asked) return;
      const { token, prompt } = asked;
      const { ui } = ctx;
      const answer = (text: string | null) => {
        try {
          ui.setStatus(STATUS_KEY, JSON.stringify({ token, text }));
        } catch {
          // The session is gone; Raku releases the slot by itself.
        }
      };
      if (!request || !reply || !ctx.isIdle()) return answer(null);
      const messages = [
        ...request,
        reply,
        { role: "user" as const, content: prompt, timestamp: Date.now() },
      ];
      // One sample per settled turn; the copy is not needed again.
      request = undefined;
      reply = undefined;
      const controller = new AbortController();
      running = controller;
      // Not awaited: a command in flight must not hold up the next prompt.
      void predict(pi, ctx, messages, controller.signal)
        .catch(() => null)
        .then((text) => {
          if (running === controller) running = undefined;
          answer(controller.signal.aborted ? null : text);
        });
    },
  });
}

/** The command can be typed by hand, so its arguments may be anything. */
function parseRequest(args: string): { token: number; prompt: string } | undefined {
  try {
    const value = JSON.parse(args) as { token?: unknown; prompt?: unknown } | null;
    if (typeof value?.token === "number" && typeof value.prompt === "string") {
      return { token: value.token, prompt: value.prompt };
    }
  } catch {
    // Not a request from Raku.
  }
  return undefined;
}

async function predict(
  pi: ExtensionAPI,
  ctx: ExtensionContext,
  messages: Transcript,
  cancelled: AbortSignal,
): Promise<string | null> {
  const { model, modelRegistry, thinkingLevel } = ctx;
  if (!model) return null;
  const message = await modelRegistry
    .streamSimple(
      model,
      { messages: withoutBlockedImages(pi, convertToLlm(messages)) },
      {
        signal: AbortSignal.any([cancelled, AbortSignal.timeout(TIMEOUT_MS)]),
        sessionId: ctx.sessionManager.getSessionId(),
        // Several providers key their cache on the thinking level, so a
        // cheaper level would pay for the whole conversation again.
        reasoning: thinkingLevel === "off" ? undefined : thinkingLevel,
      },
    )
    .result();
  if (cancelled.aborted) return null;
  // Keep Pi's own cost totals honest about the extra request.
  pi.appendUsage?.({
    kind: "raku-prompt-prediction",
    provider: message.provider,
    model: message.responseModel ?? message.model,
    usage: message.usage,
  });
  if (message.stopReason !== "stop") return null;
  return message.content
    .filter((part) => part.type === "text")
    .map((part) => part.text)
    .join("");
}

/** Pi applies the user's `blockImages` setting only to its own requests. */
function withoutBlockedImages(
  pi: ExtensionAPI,
  messages: ReturnType<typeof convertToLlm>,
): ReturnType<typeof convertToLlm> {
  if (!pi.getSettings?.().images?.blockImages) return messages;
  return messages.map((message) =>
    (message.role === "user" || message.role === "toolResult") && Array.isArray(message.content)
      ? {
          ...message,
          content: message.content.map((part) =>
            part.type === "image"
              ? { type: "text" as const, text: "Image reading is disabled." }
              : part,
          ),
        }
      : message,
  ) as ReturnType<typeof convertToLlm>;
}
