const { createTranscriptState, applyTranscriptEvent } = await import(
  "../src/lib/transcript-state.ts"
);

function assertLines(
  actual: { lines: string[] },
  expected: string[],
  message: string,
) {
  if (actual.lines.join("\n") !== expected.join("\n")) {
    throw new Error(
      `${message}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual.lines)}`,
    );
  }
}

let state = createTranscriptState();

state = applyTranscriptEvent(state, "[双向-麦克风] hel", true);
state = applyTranscriptEvent(state, "[双向-扬声器] 你", true);
assertLines(
  state,
  ["[双向-麦克风] hel", "[双向-扬声器] 你"],
  "interleaved bidirectional partials keep separate rows",
);

state = applyTranscriptEvent(state, "[双向-麦克风] hello", true);
assertLines(
  state,
  ["[双向-麦克风] hello", "[双向-扬声器] 你"],
  "microphone partial updates its own row instead of the last row",
);

state = applyTranscriptEvent(state, "[双向-扬声器] 你好", false);
assertLines(
  state,
  ["[双向-麦克风] hello", "[双向-扬声器] 你好"],
  "speaker final updates its own pending row",
);

state = applyTranscriptEvent(state, "[双向-麦克风] hello there", false);
assertLines(
  state,
  ["[双向-麦克风] hello there", "[双向-扬声器] 你好"],
  "microphone final remains independent after speaker final",
);

let single = createTranscriptState();
single = applyTranscriptEvent(single, "hel", true);
single = applyTranscriptEvent(single, "hello", true);
single = applyTranscriptEvent(single, "hello", false);
assertLines(single, ["hello"], "single-channel partial behavior is preserved");

single = applyTranscriptEvent(single, "hello", false);
assertLines(single, ["hello"], "duplicate final line is not appended");

let trimmed = createTranscriptState();
for (let i = 0; i < 499; i += 1) {
  trimmed = applyTranscriptEvent(trimmed, `line ${i}`, false);
}
trimmed = applyTranscriptEvent(trimmed, "[双向-麦克风] pending", true);
trimmed = applyTranscriptEvent(trimmed, "[双向-扬声器] pending", true);
trimmed = applyTranscriptEvent(trimmed, "[双向-麦克风] final", false);
assertLines(
  {
    lines: [
      trimmed.lines[0],
      trimmed.lines[trimmed.lines.length - 2],
      trimmed.lines[trimmed.lines.length - 1],
    ],
  },
  ["line 1", "[双向-麦克风] final", "[双向-扬声器] pending"],
  "trimming keeps bidirectional partial indexes aligned",
);

console.log("Transcript state contract passed.");
