// The transcript as a pure function of events.
//
// Every front-end shows the same thing: user messages, streamed assistant text, tool calls
// with their outcome, and notices. Keeping that logic here, as a reducer with no I/O, means
// the terminal UI and the desktop renderer cannot disagree about it, and it is tested once.

import type { EventEnvelope, SubagentPayload, TranscriptMessage } from "./contracts.generated.ts";

/**
 * One line of a subagent's progress: "subagent 1 on m: tool read_file(path) [iter 2]", and once
 * it ended only how ("completed", not "complete completed"). Every front-end draws it this way;
 * the CLI's twin is src/clite/runtime/presentation.py's subagent_line.
 */
export function subagentLine({ event, index, tool, status, args, iteration, model }: SubagentPayload): string {
  const what =
    event === "complete"
      ? status || event
      : `${event} ${event === "tool" && args ? `${tool}(${args})` : tool || status}`;
  const where = iteration ? ` [iter ${iteration}]` : "";
  const on = model ? ` on ${model}` : "";
  return `subagent ${index + 1}${on}: ${what.trim()}${where}`;
}

export type TranscriptItem =
  | { kind: "user"; text: string }
  | { kind: "assistant"; text: string; streaming: boolean }
  | { kind: "reasoning"; text: string }
  | {
      kind: "tool";
      callId: string;
      name: string;
      preview: string;
      status: "running" | "ok" | "failed";
      duration: number | null;
    }
  | { kind: "notice"; level: "info" | "error"; text: string };

export interface TranscriptState {
  items: TranscriptItem[];
  busy: boolean;
}

/** An action outside the event stream: replace the transcript wholesale, for a bulk
 *  load (stored history, a recovered session). Pure, like `reduce` itself. */
export type TranscriptAction = { kind: "hydrate"; items: TranscriptItem[] };

export const emptyTranscript: TranscriptState = { items: [], busy: false };

/** Apply a non-event action to the transcript. `hydrate` swaps the items in one step —
 *  the stored history is a snapshot of settled lines, so `busy` keeps its value. */
export function apply(state: TranscriptState, action: TranscriptAction): TranscriptState {
  switch (action.kind) {
    case "hydrate":
      return { items: action.items, busy: state.busy };
  }
}

/** The stored history (from `session.history`) as transcript items. */
export function fromHistory(messages: TranscriptMessage[]): TranscriptState {
  const items: TranscriptItem[] = [];
  for (const message of messages) {
    if (message.role === "tool") {
      items.push({ kind: "tool", callId: "", name: message.tool_name, preview: "", status: "ok", duration: null });
    } else if (message.role === "user" && message.text) {
      items.push({ kind: "user", text: message.text });
    } else if (message.role === "assistant" && message.text) {
      items.push({ kind: "assistant", text: message.text, streaming: false });
    }
  }
  return { items, busy: false };
}

export function addUserMessage(state: TranscriptState, text: string): TranscriptState {
  return { ...state, items: [...state.items, { kind: "user", text }] };
}

/**
 * The transcript without its last exchange: the last user message and everything after it,
 * which is what the backend's `/undo` and `/retry` remove from the history. Unchanged when
 * there is no user message.
 */
export function dropLastExchange(state: TranscriptState): TranscriptState {
  const at = state.items.findLastIndex((item) => item.kind === "user");
  return at === -1 ? state : { ...state, items: state.items.slice(0, at) };
}

function replaceLast(items: TranscriptItem[], item: TranscriptItem): TranscriptItem[] {
  return [...items.slice(0, -1), item];
}

/**
 * Where the answer still streaming sits, if it is still the open piece of the turn: the last
 * item, or the last one before a run of notices. A notice (a slash command's output, a retry
 * line, a subagent's progress) can arrive while the answer streams; the answer goes on in the
 * same item, with the notices below it, instead of breaking in two and then landing whole a
 * second time when message.complete brings its full text. -1 when no answer is open.
 */
function openAnswerAt(items: TranscriptItem[]): number {
  let at = items.length - 1;
  while (at >= 0 && items[at]?.kind === "notice") at -= 1;
  const item = items[at];
  return item?.kind === "assistant" && item.streaming ? at : -1;
}

function replaceAt(items: TranscriptItem[], at: number, item: TranscriptItem): TranscriptItem[] {
  return [...items.slice(0, at), item, ...items.slice(at + 1)];
}

/** Apply one event. Never mutates `state`. Unknown events leave it unchanged. */
export function reduce(state: TranscriptState, event: EventEnvelope): TranscriptState {
  const { items } = state;
  const last = items[items.length - 1];
  switch (event.type) {
    case "turn.start":
      return { ...state, busy: true };

    case "message.delta": {
      const at = openAnswerAt(items);
      const open = items[at];
      if (open?.kind === "assistant") {
        return { ...state, items: replaceAt(items, at, { ...open, text: open.text + event.payload.text }) };
      }
      return { ...state, items: [...items, { kind: "assistant", text: event.payload.text, streaming: true }] };
    }

    case "reasoning.delta":
      if (last?.kind === "reasoning") {
        return { ...state, items: replaceLast(items, { ...last, text: last.text + event.payload.text }) };
      }
      return { ...state, items: [...items, { kind: "reasoning", text: event.payload.text }] };

    case "message.complete": {
      const at = openAnswerAt(items);
      const open = items[at];
      if (open?.kind === "assistant") {
        // The message as kept can differ from what streamed: a refusal partway through is
        // replaced by the refusal notice, and a plugin may rewrite the answer.
        const text = event.payload.text || open.text;
        return { ...state, items: replaceAt(items, at, { ...open, text, streaming: false }) };
      }
      // Nothing was streamed (streaming off, or a provider that does not stream).
      return event.payload.text
        ? { ...state, items: [...items, { kind: "assistant", text: event.payload.text, streaming: false }] }
        : state;
    }

    case "tool.start":
      return {
        ...state,
        items: [
          ...items,
          {
            kind: "tool",
            callId: event.payload.call_id,
            name: event.payload.name,
            preview: event.payload.preview,
            status: "running",
            duration: null,
          },
        ],
      };

    case "tool.complete":
      return {
        ...state,
        items: items.map((item) =>
          item.kind === "tool" && item.callId === event.payload.call_id
            ? { ...item, status: event.payload.failed ? "failed" : "ok", duration: event.payload.duration }
            : item,
        ),
      };

    case "status.update":
      return {
        ...state,
        items: [...items, { kind: "notice", level: "info", text: `[${event.payload.kind}] ${event.payload.text}` }],
      };

    case "subagent.update":
      return { ...state, items: [...items, { kind: "notice", level: "info", text: subagentLine(event.payload) }] };

    case "error":
      return { ...state, items: [...items, { kind: "notice", level: "error", text: event.payload.message }] };

    case "turn.complete": {
      const settled = items.map((item) =>
        item.kind === "assistant" && item.streaming ? { ...item, streaming: false } : item,
      );
      if (event.payload.interrupted) settled.push({ kind: "notice", level: "info", text: "(interrupted)" });
      else if (event.payload.error)
        settled.push({ kind: "notice", level: "error", text: event.payload.final_response || event.payload.error });
      return { items: settled, busy: false };
    }

    default:
      return state;
  }
}
