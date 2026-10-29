type AudioDevice = { id: string; name: string };

function assertEqual(actual: string, expected: string, message: string) {
  if (actual !== expected) {
    throw new Error(`${message}: expected ${expected}, got ${actual}`);
  }
}

const devices: AudioDevice[] = [
  { id: "speaker-a", name: "Speakers (Realtek Audio)" },
  { id: "speaker-b", name: "Headphones (USB Audio)" },
];

const { modeRequiresVirtualAudioDriver, selectAvailableDeviceName } = await import(
  "../src/lib/device-selection.ts"
);

assertEqual(
  selectAvailableDeviceName("Headphones (USB Audio)", devices),
  "Headphones (USB Audio)",
  "keeps a still-connected saved device",
);

assertEqual(
  selectAvailableDeviceName("wasapi/{old-guid}", devices),
  "Speakers (Realtek Audio)",
  "replaces stale speaker selections with the first available device",
);

assertEqual(
  selectAvailableDeviceName("", devices),
  "Speakers (Realtek Audio)",
  "uses the first available device when no device is selected",
);

assertEqual(
  selectAvailableDeviceName("wasapi/{old-guid}", []),
  "",
  "clears stale selections when no devices are available",
);

function assertBoolean(actual: boolean, expected: boolean, message: string) {
  if (actual !== expected) {
    throw new Error(`${message}: expected ${expected}, got ${actual}`);
  }
}

assertBoolean(
  modeRequiresVirtualAudioDriver("microphone"),
  true,
  "microphone mode requires virtual audio driver",
);

assertBoolean(
  modeRequiresVirtualAudioDriver("speaker"),
  true,
  "speaker mode requires virtual audio driver",
);

assertBoolean(
  modeRequiresVirtualAudioDriver("bidirectional"),
  true,
  "bidirectional mode requires virtual audio driver",
);

assertBoolean(
  modeRequiresVirtualAudioDriver("zh2_target"),
  false,
  "local zh2_target mode does not require virtual audio driver",
);

assertBoolean(
  modeRequiresVirtualAudioDriver("source2_zh"),
  false,
  "local source2_zh mode does not require virtual audio driver",
);

console.log("Device selection contract passed.");
