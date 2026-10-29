// Typed wrappers for Tauri IPC.

import { Channel, invoke } from "@tauri-apps/api/core";

export type AudioDevice = { id: string; name: string };
export type ModelType = "doubao" | "qwen";
export type VoiceCloneFrequency = "once" | "always";
export type TranslationMode =
  | "microphone"
  | "speaker"
  | "bidirectional"
  | "zh2_target"
  | "source2_zh";

export type DriverStatus = { installed: boolean; message: string };

export type SystemAudioDeviceSnapshot = { id: string; name: string };
export type SystemAudioRoleDefaultsSnapshot = {
  console: SystemAudioDeviceSnapshot | null;
  multimedia: SystemAudioDeviceSnapshot | null;
  communications: SystemAudioDeviceSnapshot | null;
};
export type SystemAudioDefaultsSnapshot = {
  input: SystemAudioDeviceSnapshot | null;
  output: SystemAudioDeviceSnapshot | null;
  system_output: SystemAudioDeviceSnapshot | null;
  input_roles?: SystemAudioRoleDefaultsSnapshot | null;
  output_roles?: SystemAudioRoleDefaultsSnapshot | null;
};

export type GlossaryTermInput = {
  source: string;
  target?: string | null;
  source_language?: string | null;
  target_language?: string | null;
  note?: string | null;
  enabled?: boolean;
  custom_direction?: boolean;
};

export type SessionStartRequest = {
  source_language: string;
  target_language: string;
  input_device: string | null;
  output_device: string | null;
  mode: TranslationMode;
  voice_clone_frequency?: VoiceCloneFrequency | null;
  source_language_recognition?: boolean | null;
  audio_enabled: boolean;
  model: ModelType;
  qwen_api_key: string;
  qwen_model: string;
  app_id: string;
  doubao_app_key: string;
  glossary?: GlossaryTermInput[];
};

export type TranslatorEvent =
  | { kind: "source_text"; text: string; partial?: boolean }
  | { kind: "translation_text"; text: string; partial?: boolean }
  | { kind: "output_audio"; pcm16: number[] }
  | { kind: "status"; message: string }
  | { kind: "error"; message: string };

export const listInputDevices = (): Promise<AudioDevice[]> =>
  invoke("list_input_devices");

export const listOutputDevices = (): Promise<AudioDevice[]> =>
  invoke("list_output_devices");

export const startSession = (
  req: SessionStartRequest,
  onEvent: (event: TranslatorEvent) => void,
): Promise<void> => {
  const channel = new Channel<TranslatorEvent>(onEvent);
  return invoke("start_session", { req, onEvent: channel });
};

export const stopSession = (): Promise<void> => invoke("stop_session");

export const driverStatus = (): Promise<DriverStatus> =>
  invoke("driver_status");

export const configureSystemAudioTranslation = (
  configureInput: boolean,
  configureOutput: boolean,
): Promise<SystemAudioDefaultsSnapshot> =>
  invoke("configure_system_audio_translation", {
    configureInput,
    configureOutput,
  });

export const systemAudioRestoreStatus =
  (): Promise<SystemAudioDefaultsSnapshot | null> =>
    invoke("system_audio_restore_status");

export const restoreSystemAudioDefaults = (): Promise<void> =>
  invoke("restore_system_audio_defaults");
