export type DeviceNameOption = {
  name: string;
};

export type TranslationMode =
  | "microphone"
  | "speaker"
  | "bidirectional"
  | "zh2_target"
  | "source2_zh";

export function selectAvailableDeviceName(
  current: string | null | undefined,
  devices: readonly DeviceNameOption[],
): string {
  const selected = current?.trim() ?? "";
  if (selected && devices.some((device) => device.name === selected)) {
    return selected;
  }
  return devices[0]?.name ?? "";
}

export function modeRequiresVirtualAudioDriver(mode: TranslationMode): boolean {
  return mode === "microphone" || mode === "speaker" || mode === "bidirectional";
}
