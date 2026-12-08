// Spike #22, compile-time only: what a TypeScript caller can write against each item shape.
import type { Response } from 'openai/resources/responses/responses';

export function mcpShape(r: Response): string | null | undefined {
  for (const item of r.output) {
    if (item.type === 'mcp_call') return item.output; // narrows to McpCall: typed access
  }
  return null;
}

export function extShape(r: Response): unknown {
  for (const item of r.output) {
    // @ts-expect-error -- 'sandcrab:tool_call' is not in the ResponseOutputItem union: no overlap.
    if (item.type === 'sandcrab:tool_call') return item;
  }
  // What a caller has to write instead: leave the SDK types.
  const ext = (r.output as unknown as Array<{ type: string; output?: string }>).find((i) => i.type === 'sandcrab:tool_call');
  return ext?.output;
}
