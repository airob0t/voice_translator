const MAX_TRANSCRIPT_LINES = 500;
const DEFAULT_PARTIAL_KEY = "__default__";
const BIDIRECTIONAL_PREFIX = /^\[(双向-[^\]]+)\]\s*/;

export type TranscriptState = {
  lines: string[];
  partialLineIndexes: Record<string, number>;
};

export function createTranscriptState(): TranscriptState {
  return {
    lines: [],
    partialLineIndexes: {},
  };
}

export function applyTranscriptEvent(
  state: TranscriptState,
  text: string,
  partial: boolean | undefined,
): TranscriptState {
  const key = partialKeyForText(text);
  const isPartial = partial === true;
  const existingIndex = validPartialIndex(state, key);

  if (isPartial) {
    if (existingIndex !== null) {
      return replacePartialLine(state, key, existingIndex, text);
    }
    return appendPartialLine(state, key, text);
  }

  if (existingIndex !== null) {
    return finalizePartialLine(state, key, existingIndex, text);
  }

  const partialLineIndexes = removePartialKey(state.partialLineIndexes, key);
  if (state.lines[state.lines.length - 1] === text) {
    return { lines: state.lines, partialLineIndexes };
  }

  return trimTranscript({
    lines: [...state.lines, text],
    partialLineIndexes,
  });
}

function partialKeyForText(text: string): string {
  return BIDIRECTIONAL_PREFIX.exec(text)?.[1] ?? DEFAULT_PARTIAL_KEY;
}

function validPartialIndex(state: TranscriptState, key: string): number | null {
  const index = state.partialLineIndexes[key];
  if (index === undefined || index < 0 || index >= state.lines.length) {
    return null;
  }
  return index;
}

function replacePartialLine(
  state: TranscriptState,
  key: string,
  index: number,
  text: string,
): TranscriptState {
  const lines = [...state.lines];
  lines[index] = text;
  return trimTranscript({
    lines,
    partialLineIndexes: {
      ...state.partialLineIndexes,
      [key]: index,
    },
  });
}

function appendPartialLine(
  state: TranscriptState,
  key: string,
  text: string,
): TranscriptState {
  return trimTranscript({
    lines: [...state.lines, text],
    partialLineIndexes: {
      ...state.partialLineIndexes,
      [key]: state.lines.length,
    },
  });
}

function finalizePartialLine(
  state: TranscriptState,
  key: string,
  index: number,
  text: string,
): TranscriptState {
  const lines = [...state.lines];
  lines[index] = text;
  return trimTranscript({
    lines,
    partialLineIndexes: removePartialKey(state.partialLineIndexes, key),
  });
}

function removePartialKey(
  partialLineIndexes: Record<string, number>,
  key: string,
): Record<string, number> {
  const { [key]: _removed, ...remaining } = partialLineIndexes;
  return remaining;
}

function trimTranscript(state: TranscriptState): TranscriptState {
  if (state.lines.length <= MAX_TRANSCRIPT_LINES) {
    return state;
  }

  const offset = state.lines.length - MAX_TRANSCRIPT_LINES;
  const partialLineIndexes: Record<string, number> = {};
  for (const [key, index] of Object.entries(state.partialLineIndexes)) {
    if (index >= offset) {
      partialLineIndexes[key] = index - offset;
    }
  }

  return {
    lines: state.lines.slice(offset),
    partialLineIndexes,
  };
}
