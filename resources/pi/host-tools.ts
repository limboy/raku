/**
 * Raku host tools for Pi (browser_inspect, browser_act, terminal_read, terminal_write, simulator_inspect, simulator_act, send_to_project).
 *
 * Mirrors `subagent.ts`: tool declarations arrive in `RAKU_HOST_TOOLS`, and
 * invocations travel in-band over RPC `extension_ui_request` (`raku:host_tool`)
 * so Raku enforces surface ownership, permissions, and origins on the desktop.
 */
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { Type, type TSchema } from "typebox";

/** Must match `PI_HOST_TOOL_REQUEST_TITLE` in Raku's Pi driver. */
const REQUEST_TITLE = "raku:host_tool";

interface ConfiguredHostTool {
  name: string;
  description: string;
  inputSchema: Record<string, unknown>;
  readOnly: boolean;
}

type HostToolContentBlock =
  | { type: "text"; text: string }
  | {
      type: "image";
      mimeType?: string;
      mime_type?: string;
      dataBase64?: string;
      data_base64?: string;
      data?: string;
    }
  | {
      type: "blobImage";
      mimeType?: string;
      mime_type?: string;
      blobRef?: string;
      blob_ref?: string;
      pathHint?: string;
      path_hint?: string;
      width?: number;
      height?: number;
    };

interface HostToolResponsePayload {
  content?: HostToolContentBlock[];
  isError?: boolean;
}

function configuredHostTools(): ConfiguredHostTool[] {
  try {
    const parsed: unknown = JSON.parse(process.env.RAKU_HOST_TOOLS ?? "[]");
    if (!Array.isArray(parsed)) return [];
    return parsed.filter(
      (tool): tool is ConfiguredHostTool =>
        typeof tool?.name === "string" &&
        typeof tool?.description === "string" &&
        typeof tool?.inputSchema === "object" &&
        tool.inputSchema !== null,
    );
  } catch {
    return [];
  }
}

export default function (pi: ExtensionAPI) {
  const tools = configuredHostTools();
  if (tools.length === 0) return;

  for (const tool of tools) {
    pi.registerTool({
      name: tool.name,
      label: tool.name,
      description: tool.description,
      promptSnippet: tool.description,
      parameters: Type.Unsafe(tool.inputSchema) as TSchema,
      executionMode: tool.readOnly ? "parallel" : "sequential",

      async execute(toolCallId, params, signal, _onUpdate, ctx) {
        const answer = await ctx.ui.input(
          REQUEST_TITLE,
          JSON.stringify({
            callId: toolCallId,
            tool: tool.name,
            arguments: params ?? {},
          }),
          { signal },
        );
        if (answer === undefined) {
          throw new Error(
            signal?.aborted ? "The host tool call was cancelled." : "Raku did not answer the host tool call.",
          );
        }

        let payload: HostToolResponsePayload;
        try {
          payload = JSON.parse(answer) as HostToolResponsePayload;
        } catch {
          if (answer.trim().length > 0) {
            return { content: [{ type: "text", text: answer }], details: {} };
          }
          throw new Error("Raku returned an invalid host tool response.");
        }

        const blocks = Array.isArray(payload.content) ? payload.content : [];
        if (payload.isError) {
          const message = blocks
            .map((block) => (block.type === "text" ? block.text : ""))
            .filter(Boolean)
            .join("\n");
          throw new Error(message || "Host tool call failed.");
        }

        const content = blocks.map((block) => {
          if (block.type === "image") {
            return {
              type: "image" as const,
              data: block.dataBase64 ?? block.data_base64 ?? block.data ?? "",
              mimeType: block.mimeType ?? block.mime_type ?? "image/png",
            };
          }
          if (block.type === "blobImage") {
            const path = block.pathHint ?? block.path_hint ?? block.blobRef ?? block.blob_ref ?? "blob";
            return {
              type: "text" as const,
              text: `Screenshot image saved at ${path}`,
            };
          }
          return {
            type: "text" as const,
            text: block.text ?? "",
          };
        });

        return {
          content: content.length > 0 ? content : [{ type: "text", text: "{}" }],
          details: {},
        };
      },
    });
  }
}
