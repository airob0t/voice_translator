<script lang="ts">
  import { Store } from "@tauri-apps/plugin-store";
  import {
    configureSystemAudioTranslation,
    driverStatus,
    listInputDevices,
    listOutputDevices,
    startSession,
    stopSession,
    systemAudioRestoreStatus,
    restoreSystemAudioDefaults,
    type AudioDevice,
    type GlossaryTermInput,
    type ModelType,
    type SystemAudioDefaultsSnapshot,
    type TranslationMode,
    type TranslatorEvent,
  } from "$lib/ipc";
  import {
    modeRequiresVirtualAudioDriver,
    selectAvailableDeviceName,
  } from "$lib/device-selection";
  import {
    DEFAULT_SOURCE_LANGUAGE,
    DEFAULT_TARGET_LANGUAGE,
    MODEL_TWO_LANGUAGES,
    languagesForModel,
    normalizeLanguageForModel,
  } from "$lib/model-languages";
  import {
    applyTranscriptEvent,
    createTranscriptState,
    type TranscriptState,
  } from "$lib/transcript-state";

  type GlossaryTermDraft = {
    id: string;
    source: string;
    target: string;
    source_language: string;
    target_language: string;
    note: string;
    enabled: boolean;
    custom_direction: boolean;
    advanced_open: boolean;
  };
  type GlossaryTermDraftInput = Partial<GlossaryTermInput> & { custom_direction?: boolean };
  type GlossaryFilter = "all" | "enabled" | "disabled" | "issues";
  type GlossaryField = "source" | "target";
  type GlossaryValidationIssue = {
    id: string;
    row: number;
    field: GlossaryField;
    message: string;
  };
  type GlossaryDuplicateIssue = {
    otherId: string;
    message: string;
  };
  type DeletedGlossaryTerm = {
    term: GlossaryTermDraft;
    index: number;
  };

  const SYSTEM_AUDIO_CONFIRM_MESSAGE =
    "此操作会修改系统默认音频设备为星译音频设备,将会尝试翻译所有系统音频。如果你使用的应用支持手动选择星译音频设备,可以不使用此功能。是否继续?";
  const SYSTEM_AUDIO_RESTORE_MANUAL_MESSAGE =
    "请手动修改要使用的设备。";
  const FOCUSABLE_SELECTOR =
    'a[href], button:not([disabled]), textarea:not([disabled]), input:not([disabled]), select:not([disabled]), [tabindex]:not([tabindex="-1"])';
  const GLOSSARY_LANGUAGE_OPTIONS = MODEL_TWO_LANGUAGES;
  const GLOSSARY_LANGUAGE_LABELS = new Map(
    GLOSSARY_LANGUAGE_OPTIONS.map((item) => [item.code, item.label]),
  );
  const isSystemAudioPlatformSupported =
    typeof navigator !== "undefined" &&
    /(Mac|Win)/i.test(`${navigator.platform} ${navigator.userAgent}`);

  const MODES: Array<{ label: string; value: TranslationMode; help: string }> = [
    { label: "翻译说", value: "microphone", help: "物理麦 → 虚拟麦" },
    { label: "翻译听", value: "speaker", help: "虚拟扬 → 物理扬" },
    { label: "双向翻译(翻译听和说)", value: "bidirectional", help: "麦克风 + 扬声器双通道" },
    { label: "本机母语译外语", value: "zh2_target", help: "物理麦 → 物理扬" },
    { label: "本机外语译母语", value: "source2_zh", help: "物理麦 → 物理扬" },
  ];

  const SETTINGS_DEFAULTS: Record<string, unknown> = {
    model: "qwen",
    mode: "microphone",
    source_language: DEFAULT_SOURCE_LANGUAGE,
    target_language: DEFAULT_TARGET_LANGUAGE,
    multi_speaker_voice_clone: false,
    source_language_recognition: false,
    qwen_api_key: "",
    qwen_model: "qwen3.8-livetranslate-flash-realtime",
    app_id: "",
    doubao_app_key: "",
    input_device_name: "",
    output_device_name: "",
    glossary: [],
  };

  let nextGlossaryId = 0;

  let inputDevices = $state<AudioDevice[]>([]);
  let outputDevices = $state<AudioDevice[]>([]);
  let driverMessage = $state("检测中…");
  let driverInstalled = $state(false);
  let statusLines = $state<string[]>([]);
  let sourceTranscript = $state<TranscriptState>(createTranscriptState());
  let translationTranscript = $state<TranscriptState>(createTranscriptState());

  let logMenuOpen = $state(false);
  let glossaryDialogOpen = $state(false);
  let driverAlertOpen = $state(false);
  let systemAudioConfirmOpen = $state(false);
  let systemAudioRestoreAlertOpen = $state(false);
  let systemAudioRestoreAlertMessage = $state("");
  let systemAudioBusy = $state(false);
  let systemAudioRestoreSnapshot = $state<SystemAudioDefaultsSnapshot | null>(null);
  let glossaryDialogElement = $state<HTMLDivElement | null>(null);
  let glossaryDialogOpener: HTMLElement | null = null;

  let model = $state<ModelType>("qwen");
  let mode = $state<TranslationMode>("microphone");
  let inputDevice = $state("");
  let outputDevice = $state("");
  let sourceLanguage = $state(DEFAULT_SOURCE_LANGUAGE);
  let targetLanguage = $state(DEFAULT_TARGET_LANGUAGE);
  let multiSpeakerVoiceClone = $state(false);
  let sourceLanguageRecognition = $state(false);
  let qwenApiKey = $state("");
  let qwenModel = $state("qwen3.8-livetranslate-flash-realtime");
  let appId = $state("");
  let doubaoAppKey = $state("");
  let glossaryTerms = $state<GlossaryTermDraft[]>([]);
  let glossarySearch = $state("");
  let glossaryFilter = $state<GlossaryFilter>("all");
  let glossaryDirectionFilter = $state("all");
  let glossaryQuickSource = $state("");
  let glossaryQuickTarget = $state("");
  let glossaryNewCustomDirection = $state(false);
  let glossaryNewSourceLanguage = $state(DEFAULT_SOURCE_LANGUAGE);
  let glossaryNewTargetLanguage = $state(DEFAULT_TARGET_LANGUAGE);
  let glossaryAdvancedToolsOpen = $state(false);
  let glossaryBatchOpen = $state(false);
  let glossaryBatchText = $state("");
  let glossaryBatchMessage = $state("");
  let glossaryUndoDelete = $state<DeletedGlossaryTerm | null>(null);
  let glossaryUndoTimer: ReturnType<typeof setTimeout> | null = null;
  let running = $state(false);
  let stopping = $state(false);
  let sessionGeneration = 0;
  let backgroundFinalizing = false;
  let loading = $state(true);
  let settingsReady = $state(false);
  let lastError = $state("");
  let store = $state<Store | null>(null);

  let selectedMode = $derived(MODES.find((item) => item.value === mode));
  let isQwen = $derived(model === "qwen");
  let languageOptions = $derived(languagesForModel(model));
  let systemAudioEnabled = $derived(systemAudioRestoreSnapshot !== null);
  let systemAudioModeSupported = $derived(
    mode === "microphone" || mode === "speaker" || mode === "bidirectional",
  );
  let systemAudioTarget = $derived(
    mode === "microphone"
      ? "仅配置系统默认麦克风"
      : mode === "speaker"
        ? "仅配置系统默认扬声器"
        : mode === "bidirectional"
          ? "配置系统默认麦克风和扬声器"
          : "当前模式不支持系统音频翻译",
  );
  let needsInput = $derived(
    mode === "microphone" ||
      mode === "bidirectional" ||
      mode === "zh2_target" ||
      mode === "source2_zh",
  );
  let needsOutput = $derived(
    mode === "speaker" ||
      mode === "bidirectional" ||
      mode === "zh2_target" ||
      mode === "source2_zh",
  );
  let deviceRequirementSummary = $derived(
    needsInput && needsOutput
      ? "当前模式需要麦克风和扬声器"
      : needsInput
        ? "当前模式只需要麦克风"
        : needsOutput
          ? "当前模式只需要扬声器"
          : "当前模式不需要选择音频设备",
  );
  let glossaryCapabilityHint = $derived(
    model === "doubao"
      ? "模型二会尽量固定使用你指定的译名。"
      : "模型一会提高这些词的识别和翻译倾向，但不保证每次完全一致。",
  );
  let enabledGlossaryCount = $derived(
    glossaryTerms.filter((term) => term.enabled && term.source.trim().length > 0).length,
  );
  let glossaryEditingDisabled = $derived(running || loading);
  let glossaryActiveDirections = $derived(activeGlossaryDirections());
  let effectiveGlossaryCount = $derived(effectiveGlossaryTerms().length);
  let glossaryInactiveDirectionCount = $derived(glossaryInactiveDirectionTerms().length);
  let glossaryDuplicateCount = $derived(
    glossaryTerms.filter((term) => glossaryDuplicateIssue(term)).length,
  );
  let filteredGlossaryTerms = $derived(
    glossaryTerms.filter((term) => matchesGlossarySearch(term) && matchesGlossaryFilter(term)),
  );
  let glossaryIssueCount = $derived(
    glossaryTerms.filter((term) => glossaryTermNeedsAttention(term)).length,
  );
  let glossaryDirectionFilterOptions = $derived(glossaryDirectionOptions());
  let glossaryValidationIssue = $derived(firstGlossaryValidationIssue());
  let glossaryValidationMessage = $derived(
    glossaryValidationIssue
      ? `第 ${glossaryValidationIssue.row} 行${glossaryValidationIssue.message}，点击定位。`
      : "",
  );
  let glossaryLaunchSummary = $derived(glossarySummaryText());
  let glossarySessionPreview = $derived(glossarySessionPreviewText());
  let glossaryNewDirectionLabel = $derived(glossaryNewTermDirectionLabel());
  let glossaryEditLockReason = $derived(
    running
      ? "正在翻译：停止后可修改术语。"
      : loading
        ? "正在加载配置，稍后可修改术语。"
        : "",
  );
  let providerConfigurationHint = $derived(
    isQwen
      ? "请先填写 Qwen API Key"
      : appId.trim().length === 0
        ? "请先填写 App ID"
        : "请先填写豆包 App Key",
  );
  let selectedProviderConfigured = $derived(
    isQwen
      ? qwenApiKey.trim().length > 0
      : appId.trim().length > 0 && doubaoAppKey.trim().length > 0,
  );
  let hasStartConfiguration = $derived(
    !running &&
      !stopping &&
      !systemAudioBusy &&
      !loading &&
      selectedProviderConfigured &&
      glossaryValidationMessage.length === 0 &&
      (!needsInput || inputDevice.length > 0) &&
      (!needsOutput || outputDevice.length > 0),
  );
  let canStart = $derived(hasStartConfiguration);
  let requiresVirtualAudioDriver = $derived(modeRequiresVirtualAudioDriver(mode));
  let canToggleSystemAudio = $derived(
    !running &&
      !stopping &&
      !systemAudioBusy &&
      isSystemAudioPlatformSupported &&
      (systemAudioEnabled ||
        (!loading && driverInstalled && systemAudioModeSupported)),
  );
  let systemAudioButtonLabel = $derived(
    systemAudioEnabled ? "关闭系统音频翻译" : "开启系统音频翻译",
  );
  let systemAudioHint = $derived(
    systemAudioBusy
      ? "正在切换系统默认音频设备…"
      : !isSystemAudioPlatformSupported
        ? "此功能目前支持 macOS 和 Windows"
        : running
          ? "停止翻译后可修改系统默认音频设备"
          : systemAudioEnabled
            ? `已开启：${systemAudioTarget}；可点击关闭以恢复系统默认音频设备`
            : !systemAudioModeSupported
              ? "仅翻译说、翻译听、双向模式可用"
              : !driverInstalled
                ? "音频驱动未就绪，无法切换系统设备"
                : systemAudioTarget,
  );
  let sessionActionLabel = $derived(stopping ? "正在停止…" : running ? "停止翻译" : "启动实时翻译");
  let sessionActionHint = $derived(
    stopping
      ? systemAudioBusy
        ? "正在恢复系统音频设备…"
        : "正在收齐最后一句译文，请稍候"
      : running
        ? "正在翻译，可随时停止"
        : loading
          ? "正在加载配置…"
          : glossaryValidationMessage
            ? glossaryValidationMessage
            : !selectedProviderConfigured
              ? providerConfigurationHint
              : !hasStartConfiguration
                ? "完成设备配置后即可启动"
                : requiresVirtualAudioDriver && !driverInstalled
                  ? "音频驱动未就绪，点击查看提示"
                  : "配置已就绪，开始实时翻译",
  );

  function closeLogMenu() {
    logMenuOpen = false;
  }

  function toggleLogMenu() {
    logMenuOpen = !logMenuOpen;
  }

  function inputValue(event: Event): string {
    return (event.currentTarget as HTMLInputElement).value;
  }

  function selectValue(event: Event): string {
    return (event.currentTarget as HTMLSelectElement).value;
  }

  function checkedValue(event: Event): boolean {
    return (event.currentTarget as HTMLInputElement).checked;
  }

  function glossaryLanguageLabel(code: string): string {
    return (
      GLOSSARY_LANGUAGE_LABELS.get(code) ??
      languageOptions.find((item) => item.code === code)?.label ??
      code
    );
  }

  function glossaryTermSourceLanguage(term: GlossaryTermDraft): string {
    return term.custom_direction ? term.source_language || sourceLanguage : sourceLanguage;
  }

  function glossaryTermTargetLanguage(term: GlossaryTermDraft): string {
    return term.custom_direction ? term.target_language || targetLanguage : targetLanguage;
  }

  function glossaryDirectionLabel(term: GlossaryTermDraft): string {
    return `${glossaryLanguageLabel(glossaryTermSourceLanguage(term))} → ${glossaryLanguageLabel(
      glossaryTermTargetLanguage(term),
    )}`;
  }

  function createGlossaryTermDraft(input: GlossaryTermDraftInput = {}): GlossaryTermDraft {
    const customDirection =
      input.custom_direction ?? Boolean(input.source_language || input.target_language);
    return {
      id: `glossary-${nextGlossaryId++}`,
      source: input.source ?? "",
      target: input.target ?? "",
      source_language: customDirection ? input.source_language || sourceLanguage : "",
      target_language: customDirection ? input.target_language || targetLanguage : "",
      note: input.note ?? "",
      enabled: input.enabled ?? true,
      custom_direction: customDirection,
      advanced_open: false,
    };
  }

  function normalizeGlossaryTerms(input: unknown): GlossaryTermDraft[] {
    if (!Array.isArray(input)) return [];
    return input
      .filter((item): item is GlossaryTermDraftInput => item !== null && typeof item === "object")
      .map((item) => createGlossaryTermDraft(item));
  }

  function glossaryTermsForStorage(): GlossaryTermInput[] {
    return glossaryTerms.map((term) => ({
      source: term.source,
      target: term.target || null,
      source_language: term.custom_direction ? term.source_language || null : null,
      target_language: term.custom_direction ? term.target_language || null : null,
      note: term.note || null,
      enabled: term.enabled,
      custom_direction: term.custom_direction,
    }));
  }

  function glossaryTermsForSession(): GlossaryTermInput[] {
    return glossaryTerms
      .map((term) => ({
        source: term.source,
        target: term.target || null,
        source_language: term.custom_direction ? term.source_language || null : null,
        target_language: term.custom_direction ? term.target_language || null : null,
        note: term.note || null,
        enabled: term.enabled,
      }))
      .filter(
        (term) =>
          term.enabled === false ||
          Boolean(term.source.trim() || term.target?.trim() || term.note?.trim()),
      );
  }

  function focusGlossaryField(id: string, field: GlossaryField = "source") {
    requestAnimationFrame(() => {
      const target = glossaryDialogElement?.querySelector<HTMLInputElement>(
        `[data-glossary-${field}="${id}"]`,
      );
      target?.focus();
      target?.select();
      target?.scrollIntoView({ block: "center", inline: "nearest" });
    });
  }

  function defaultGlossaryNewDirection(): { source: string; target: string; label: string } {
    return (
      glossaryActiveDirections[0] ?? {
        source: sourceLanguage,
        target: targetLanguage,
        label: `${glossaryLanguageLabel(sourceLanguage)} → ${glossaryLanguageLabel(targetLanguage)}`,
      }
    );
  }

  function newGlossaryTermDirectionInput(): GlossaryTermDraftInput {
    const defaultDirection = defaultGlossaryNewDirection();
    return glossaryNewCustomDirection
      ? {
          custom_direction: true,
          source_language: glossaryNewSourceLanguage || sourceLanguage,
          target_language: glossaryNewTargetLanguage || targetLanguage,
        }
      : defaultDirection.source === sourceLanguage && defaultDirection.target === targetLanguage
        ? { custom_direction: false }
        : {
            custom_direction: true,
            source_language: defaultDirection.source,
            target_language: defaultDirection.target,
          };
  }

  function addGlossaryTerm(input: GlossaryTermDraftInput = {}) {
    if (glossaryEditingDisabled) return;
    const next = createGlossaryTermDraft({
      ...newGlossaryTermDirectionInput(),
      ...input,
    });
    glossarySearch = "";
    glossaryFilter = "all";
    glossaryTerms = [...glossaryTerms, next];
    focusGlossaryField(next.id, "source");
  }

  function addQuickGlossaryTerm() {
    const source = glossaryQuickSource.trim();
    const target = glossaryQuickTarget.trim();
    if (!source && !target) {
      addGlossaryTerm();
      return;
    }

    addGlossaryTerm({
      source,
      target,
    });
    glossaryQuickSource = "";
    glossaryQuickTarget = "";
  }

  function addExampleGlossaryTerm() {
    if (glossaryEditingDisabled) return;
    addGlossaryTerm({
      source: "星译",
      target: "Xingyi",
      note: "品牌名示例",
    });
  }

  function updateGlossaryTerm(id: string, patch: Partial<GlossaryTermDraft>) {
    if (glossaryEditingDisabled) return;
    glossaryTerms = glossaryTerms.map((term) => (term.id === id ? { ...term, ...patch } : term));
  }

  function setGlossaryTermAdvancedOpen(id: string, advancedOpen: boolean) {
    glossaryTerms = glossaryTerms.map((term) =>
      term.id === id ? { ...term, advanced_open: advancedOpen } : term,
    );
  }

  function toggleGlossaryTermDirection(term: GlossaryTermDraft, customDirection: boolean) {
    updateGlossaryTerm(
      term.id,
      customDirection
        ? {
            custom_direction: true,
            source_language: term.source_language || sourceLanguage,
            target_language: term.target_language || targetLanguage,
          }
        : {
            custom_direction: false,
            source_language: "",
            target_language: "",
          },
    );
  }

  function clearGlossaryUndoTimer() {
    if (glossaryUndoTimer) clearTimeout(glossaryUndoTimer);
    glossaryUndoTimer = null;
  }

  function removeGlossaryTerm(id: string) {
    if (glossaryEditingDisabled) return;
    const index = glossaryTerms.findIndex((term) => term.id === id);
    if (index === -1) return;
    clearGlossaryUndoTimer();
    glossaryUndoDelete = { term: glossaryTerms[index], index };
    glossaryTerms = glossaryTerms.filter((term) => term.id !== id);
    glossaryUndoTimer = setTimeout(() => {
      glossaryUndoDelete = null;
      glossaryUndoTimer = null;
    }, 5000);
  }

  function undoRemoveGlossaryTerm() {
    if (glossaryEditingDisabled) return;
    if (!glossaryUndoDelete) return;
    clearGlossaryUndoTimer();
    const { term, index } = glossaryUndoDelete;
    const next = [...glossaryTerms];
    next.splice(Math.min(index, next.length), 0, term);
    glossaryTerms = next;
    glossaryUndoDelete = null;
    focusGlossaryField(term.id, "source");
  }

  function glossaryRowNumber(id: string): number {
    const index = glossaryTerms.findIndex((term) => term.id === id);
    return index === -1 ? 0 : index + 1;
  }

  function glossaryTermValidationIssue(term: GlossaryTermDraft): GlossaryValidationIssue | null {
    if (!term.enabled) return null;
    if (!glossaryTermMatchesActiveDirection(term)) return null;
    if (term.source.trim().length === 0) {
      return {
        id: term.id,
        row: glossaryRowNumber(term.id),
        field: "source",
        message: "缺少原文 / 识别词",
      };
    }
    if (term.target.trim().length === 0) {
      return {
        id: term.id,
        row: glossaryRowNumber(term.id),
        field: "target",
        message: "缺少指定译文",
      };
    }
    return null;
  }

  function firstGlossaryValidationIssue(): GlossaryValidationIssue | null {
    for (const term of glossaryTerms) {
      const issue = glossaryTermValidationIssue(term);
      if (issue) return issue;
    }
    return null;
  }

  function glossaryDedupeKey(term: GlossaryTermDraft): string | null {
    const source = term.source.trim().toLocaleLowerCase();
    if (!term.enabled || source.length === 0) return null;
    return `${glossaryTermSourceLanguage(term)}\u0000${glossaryTermTargetLanguage(term)}\u0000${source}`;
  }

  function glossaryDuplicateIssue(term: GlossaryTermDraft): GlossaryDuplicateIssue | null {
    const key = glossaryDedupeKey(term);
    if (!key) return null;
    if (!glossaryTermMatchesActiveDirection(term)) return null;
    const duplicates = glossaryTerms.filter((item) => glossaryDedupeKey(item) === key);
    if (duplicates.length < 2) return null;
    const last = duplicates[duplicates.length - 1];
    const other = term.id === last.id ? duplicates[duplicates.length - 2] : last;
    const otherRow = glossaryRowNumber(other.id);
    return {
      otherId: other.id,
      message:
        term.id === last.id
          ? `覆盖第 ${otherRow} 行同方向术语`
          : `与第 ${otherRow} 行重复，后面的会生效`,
    };
  }

  function removeDuplicateGlossaryTermsKeeping(id: string) {
    if (glossaryEditingDisabled) return;
    const term = glossaryTerms.find((item) => item.id === id);
    if (!term) return;
    const key = glossaryDedupeKey(term);
    if (!key) return;
    glossaryTerms = glossaryTerms.filter(
      (item) => item.id === id || glossaryDedupeKey(item) !== key,
    );
    focusGlossaryField(id, "source");
  }

  function parseGlossaryDirectionFilter(value: string): { source: string; target: string } | null {
    if (value === "all") return null;
    const [source, target] = value.split("->");
    if (!source || !target) return null;
    return { source, target };
  }

  function glossaryDirectionFilterValue(term: GlossaryTermDraft): string {
    return `${glossaryTermSourceLanguage(term)}->${glossaryTermTargetLanguage(term)}`;
  }

  function glossaryDirectionOptions(): Array<{ value: string; label: string }> {
    const seen = new Set<string>();
    const options = [
      {
        value: `${sourceLanguage}->${targetLanguage}`,
        label: `默认语言对 ${glossaryLanguageLabel(sourceLanguage)} → ${glossaryLanguageLabel(targetLanguage)}`,
      },
    ];
    seen.add(options[0].value);

    for (const term of glossaryTerms) {
      const value = glossaryDirectionFilterValue(term);
      if (seen.has(value)) continue;
      seen.add(value);
      options.push({ value, label: glossaryDirectionLabel(term) });
    }

    return options;
  }

  function activeGlossaryDirections(): Array<{ source: string; target: string; label: string }> {
    const forward = { source: sourceLanguage, target: targetLanguage };
    const reverse = { source: targetLanguage, target: sourceLanguage };
    const pairs =
      mode === "speaker" || mode === "source2_zh"
        ? [reverse]
        : mode === "bidirectional"
          ? [forward, reverse]
          : [forward];

    const seen = new Set<string>();
    return pairs
      .filter((pair) => {
        const key = `${pair.source}->${pair.target}`;
        if (seen.has(key)) return false;
        seen.add(key);
        return true;
      })
      .map((pair) => ({
        ...pair,
        label: `${glossaryLanguageLabel(pair.source)} → ${glossaryLanguageLabel(pair.target)}`,
      }));
  }

  function glossaryTermMatchesActiveDirection(term: GlossaryTermDraft): boolean {
    const source = glossaryTermSourceLanguage(term);
    const target = glossaryTermTargetLanguage(term);
    return glossaryActiveDirections.some(
      (direction) => direction.source === source && direction.target === target,
    );
  }

  function glossaryTermHasContent(term: GlossaryTermDraft): boolean {
    return Boolean(term.source.trim() || term.target.trim() || term.note.trim());
  }

  function glossaryInactiveDirectionTerms(): GlossaryTermDraft[] {
    return glossaryTerms.filter(
      (term) => glossaryTermIsInactiveForCurrentDirection(term) && glossaryTermHasContent(term),
    );
  }

  function glossaryTermIsInactiveForCurrentDirection(term: GlossaryTermDraft): boolean {
    return term.enabled && !glossaryTermMatchesActiveDirection(term);
  }

  function glossaryTermNeedsAttention(term: GlossaryTermDraft): boolean {
    return Boolean(glossaryTermValidationIssue(term) || glossaryDuplicateIssue(term));
  }

  function effectiveGlossaryTerms(): GlossaryTermDraft[] {
    const seen = new Set<string>();
    const terms: GlossaryTermDraft[] = [];
    for (const term of [...glossaryTerms].reverse()) {
      if (!term.enabled) continue;
      if (term.source.trim().length === 0 || term.target.trim().length === 0) continue;
      if (!glossaryTermMatchesActiveDirection(term)) continue;
      const key = glossaryDedupeKey(term);
      if (!key || seen.has(key)) continue;
      seen.add(key);
      terms.push(term);
    }
    return terms.reverse();
  }

  function glossarySummaryText(): string {
    if (glossaryTerms.length === 0) return "未配置术语";
    const parts = [`本次会话将使用 ${effectiveGlossaryCount} 条`];
    if (glossaryIssueCount > 0) parts.push(`${glossaryIssueCount} 条需处理`);
    if (glossaryInactiveDirectionCount > 0) {
      parts.push(`${glossaryInactiveDirectionCount} 条其他方向本次不使用`);
    }
    return parts.join(" · ");
  }

  function glossarySessionPreviewText(): string {
    const directionText = glossaryActiveDirections.map((item) => item.label).join("、");
    const issueText =
      glossaryIssueCount > 0
        ? `；当前方向内 ${glossaryIssueCount} 条存在缺失或重复，可点击定位`
        : "";
    const mismatchText =
      glossaryInactiveDirectionCount > 0
        ? `；另有 ${glossaryInactiveDirectionCount} 条其他方向术语已保存，本次不使用`
        : "";
    return `当前方向：${directionText}。将生效 ${effectiveGlossaryCount} 条${issueText}${mismatchText}。`;
  }

  function glossaryNewTermDirectionLabel(): string {
    if (!glossaryNewCustomDirection) {
      return defaultGlossaryNewDirection().label;
    }
    return `${glossaryLanguageLabel(glossaryNewSourceLanguage)} → ${glossaryLanguageLabel(
      glossaryNewTargetLanguage,
    )}`;
  }

  function setGlossaryNewCustomDirection(customDirection: boolean) {
    glossaryNewCustomDirection = customDirection;
    if (customDirection) {
      const defaultDirection = defaultGlossaryNewDirection();
      glossaryNewSourceLanguage = defaultDirection.source;
      glossaryNewTargetLanguage = defaultDirection.target;
    }
  }

  function matchesGlossarySearch(term: GlossaryTermDraft): boolean {
    const query = glossarySearch.trim().toLocaleLowerCase();
    if (!query) return true;
    return [term.source, term.target, term.note, glossaryDirectionLabel(term)]
      .join(" ")
      .toLocaleLowerCase()
      .includes(query);
  }

  function matchesGlossaryDirection(term: GlossaryTermDraft): boolean {
    return (
      glossaryDirectionFilter === "all" ||
      glossaryDirectionFilterValue(term) === glossaryDirectionFilter
    );
  }

  function clearGlossaryFilters() {
    glossarySearch = "";
    glossaryFilter = "all";
    glossaryDirectionFilter = "all";
  }

  function matchesGlossaryFilter(term: GlossaryTermDraft): boolean {
    if (glossaryFilter === "enabled") return term.enabled && matchesGlossaryDirection(term);
    if (glossaryFilter === "disabled") return !term.enabled && matchesGlossaryDirection(term);
    if (glossaryFilter === "issues") {
      return glossaryTermNeedsAttention(term) && matchesGlossaryDirection(term);
    }
    return matchesGlossaryDirection(term);
  }

  function focusGlossaryIssue(issue: GlossaryValidationIssue | null = glossaryValidationIssue) {
    if (!issue) return;
    clearGlossaryFilters();
    focusGlossaryField(issue.id, issue.field);
  }

  function focusGlossaryRelatedTerm(id: string) {
    clearGlossaryFilters();
    focusGlossaryField(id, "source");
  }

  function focusFirstGlossaryAttention() {
    glossaryFilter = "issues";
    glossaryDirectionFilter = "all";
    glossarySearch = "";
    const term = glossaryTerms.find((item) => glossaryTermNeedsAttention(item));
    if (!term) return;
    const validationIssue = glossaryTermValidationIssue(term);
    focusGlossaryField(term.id, validationIssue?.field ?? "source");
  }

  function handleGlossaryTargetKeydown(event: KeyboardEvent) {
    if (event.key !== "Enter" || event.isComposing) return;
    event.preventDefault();
    addGlossaryTerm();
  }

  function handleGlossaryQuickKeydown(event: KeyboardEvent) {
    if (event.key !== "Enter" || event.isComposing) return;
    event.preventDefault();
    addQuickGlossaryTerm();
  }

  function parseGlossaryBatchLine(
    line: string,
  ): { source: string; target: string; note: string } | null {
    const trimmed = line.trim();
    if (!trimmed) return null;
    const separator = trimmed.includes("\t") ? "\t" : trimmed.includes(",") ? "," : "，";
    const [source = "", target = "", ...rest] = trimmed.split(separator);
    const normalizedSource = source.trim();
    const normalizedTarget = target.trim();
    if (!normalizedSource && !normalizedTarget) return null;
    return {
      source: normalizedSource,
      target: normalizedTarget,
      note: rest.join(separator).trim(),
    };
  }

  function importGlossaryBatch() {
    if (glossaryEditingDisabled) return;
    const parsed = glossaryBatchText
      .split(/\r?\n/)
      .map(parseGlossaryBatchLine)
      .filter(
        (item): item is { source: string; target: string; note: string } => item !== null,
      );

    if (parsed.length === 0) {
      glossaryBatchMessage = "未识别到可导入内容。请按“原文 Tab 译文”每行一条粘贴。";
      return;
    }

    const direction = newGlossaryTermDirectionInput();
    const nextTerms = parsed.map((item) =>
      createGlossaryTermDraft({
        ...direction,
        source: item.source,
        target: item.target,
        note: item.note,
      }),
    );

    glossaryTerms = [...glossaryTerms, ...nextTerms];
    glossarySearch = "";
    glossaryFilter = "all";
    glossaryBatchText = "";
    glossaryBatchMessage = `已导入 ${nextTerms.length} 条术语。`;
    focusGlossaryField(nextTerms[0].id, "source");
  }

  async function copyGlossaryExport() {
    const exportText = glossaryTerms
      .map((term) =>
        [
          term.source.trim(),
          term.target.trim(),
          glossaryDirectionLabel(term),
          term.enabled ? "启用" : "停用",
          term.note.trim(),
        ].join("\t"),
      )
      .join("\n");
    try {
      await navigator.clipboard.writeText(exportText);
      glossaryBatchMessage = exportText
        ? "已复制为制表符分隔文本，可粘贴到表格。"
        : "暂无术语可导出。";
    } catch (error) {
      glossaryBatchMessage = `复制失败：${String(error)}`;
    }
  }

  function focusGlossaryDialog() {
    requestAnimationFrame(() => {
      if (!glossaryDialogOpen) return;
      const firstFocusable =
        glossaryDialogElement?.querySelector<HTMLElement>(FOCUSABLE_SELECTOR);
      (firstFocusable ?? glossaryDialogElement)?.focus();
    });
  }

  function openGlossaryDialog(event?: Event) {
    glossaryDialogOpener =
      event?.currentTarget instanceof HTMLElement
        ? event.currentTarget
        : document.activeElement instanceof HTMLElement
          ? document.activeElement
          : null;
    glossaryDialogOpen = true;
    logMenuOpen = false;
    focusGlossaryDialog();
  }

  function closeGlossaryDialog() {
    glossaryDialogOpen = false;
    const opener = glossaryDialogOpener;
    glossaryDialogOpener = null;
    requestAnimationFrame(() => opener?.focus());
  }

  function handleGlossaryDialogKeydown(event: KeyboardEvent) {
    if (event.key === "Escape") {
      event.stopPropagation();
      closeGlossaryDialog();
      return;
    }

    if (event.key !== "Tab") return;

    const focusable = Array.from(
      glossaryDialogElement?.querySelectorAll<HTMLElement>(FOCUSABLE_SELECTOR) ?? [],
    );

    if (focusable.length === 0) {
      event.preventDefault();
      glossaryDialogElement?.focus();
      return;
    }

    const first = focusable[0];
    const last = focusable[focusable.length - 1];
    const active = document.activeElement;

    if (event.shiftKey && active === first) {
      event.preventDefault();
      last.focus();
    } else if (!event.shiftKey && active === last) {
      event.preventDefault();
      first.focus();
    }
  }

  function closeDriverAlert() {
    driverAlertOpen = false;
  }

  function closeSystemAudioConfirm() {
    if (systemAudioBusy) return;
    systemAudioConfirmOpen = false;
  }

  function closeSystemAudioRestoreAlert() {
    systemAudioRestoreAlertOpen = false;
  }

  function pushStatus(message: string) {
    statusLines = [...statusLines, message].slice(-200);
  }

  function handleTranslatorEvent(event: TranslatorEvent) {
    if (event.kind === "source_text") {
      sourceTranscript = applyTranscriptEvent(sourceTranscript, event.text, event.partial);
    } else if (event.kind === "translation_text") {
      translationTranscript = applyTranscriptEvent(
        translationTranscript,
        event.text,
        event.partial,
      );
    } else if (event.kind === "status") {
      pushStatus(event.message);
      if (event.message === "已停止") {
        running = false;
        if (!stopping && !backgroundFinalizing) void restoreSystemAudioTranslation("翻译已停止，系统默认音频设备已恢复");
      }
    } else if (event.kind === "error") {
      lastError = event.message;
      pushStatus(`❌ ${event.message}`);
      running = false;
      if (!stopping && !backgroundFinalizing) void restoreSystemAudioTranslation("翻译已结束，系统默认音频设备已恢复");
    }
  }

  async function refreshDevices() {
    try {
      inputDevices = await listInputDevices();
      outputDevices = await listOutputDevices();
      inputDevice = selectAvailableDeviceName(inputDevice, inputDevices);
      outputDevice = selectAvailableDeviceName(outputDevice, outputDevices);
      const status = await driverStatus();
      driverInstalled = status.installed;
      driverMessage = status.message;
      driverAlertOpen = !status.installed && requiresVirtualAudioDriver;
    } catch (error) {
      lastError = String(error);
      driverInstalled = false;
      driverMessage = String(error);
      driverAlertOpen = requiresVirtualAudioDriver;
    }
  }

  function systemAudioConfigureTargets() {
    return {
      configureInput: mode === "microphone" || mode === "bidirectional",
      configureOutput: mode === "speaker" || mode === "bidirectional",
    };
  }

  function toggleSystemAudioTranslation() {
    if (systemAudioEnabled) {
      void restoreSystemAudioTranslation("已关闭系统音频翻译，系统默认音频设备已恢复");
      return;
    }
    if (!canToggleSystemAudio) {
      if (!driverInstalled) driverAlertOpen = true;
      return;
    }
    systemAudioConfirmOpen = true;
  }

  async function confirmSystemAudioTranslation() {
    if (!canToggleSystemAudio || systemAudioEnabled) return;
    const { configureInput, configureOutput } = systemAudioConfigureTargets();
    systemAudioBusy = true;
    lastError = "";
    try {
      const snapshot = await configureSystemAudioTranslation(configureInput, configureOutput);
      systemAudioRestoreSnapshot = snapshot;
      systemAudioConfirmOpen = false;
      pushStatus(`已开启系统音频翻译：${systemAudioTarget}`);
    } catch (error) {
      lastError = String(error);
      pushStatus(`❌ ${String(error)}`);
    } finally {
      systemAudioBusy = false;
    }
  }

  async function restoreSystemAudioTranslation(successMessage?: string) {
    const snapshot = systemAudioRestoreSnapshot;
    if (!snapshot || systemAudioBusy) return;
    systemAudioBusy = true;
    try {
      await restoreSystemAudioDefaults();
      systemAudioRestoreSnapshot = null;
      if (successMessage) pushStatus(successMessage);
    } catch (error) {
      const message = String(error);
      lastError = message;
      systemAudioRestoreAlertMessage = message.includes(SYSTEM_AUDIO_RESTORE_MANUAL_MESSAGE)
        ? message
        : `恢复系统默认音频设备失败：${message}。${SYSTEM_AUDIO_RESTORE_MANUAL_MESSAGE}`;
      systemAudioRestoreAlertOpen = true;
      pushStatus(`❌ 恢复系统默认音频设备失败：${message}`);
    } finally {
      systemAudioBusy = false;
    }
  }

  async function loadSystemAudioRestoreStatus() {
    const snapshot = await systemAudioRestoreStatus();
    systemAudioRestoreSnapshot = snapshot;
    if (snapshot) {
      pushStatus("检测到上次系统音频翻译尚未恢复，可点击关闭以恢复系统默认音频设备");
    }
  }

  async function loadSettings() {
    const loaded = await Store.load("settings.json", {
      defaults: SETTINGS_DEFAULTS,
      autoSave: 200,
    });
    store = loaded;
    const loadedModel = (await loaded.get<ModelType>("model")) ?? "qwen";
    model = loadedModel;
    mode = (await loaded.get<TranslationMode>("mode")) ?? "microphone";
    sourceLanguage = normalizeLanguageForModel(
      await loaded.get<string>("source_language"),
      DEFAULT_SOURCE_LANGUAGE,
      loadedModel,
    );
    targetLanguage = normalizeLanguageForModel(
      await loaded.get<string>("target_language"),
      DEFAULT_TARGET_LANGUAGE,
      loadedModel,
    );
    multiSpeakerVoiceClone = (await loaded.get<boolean>("multi_speaker_voice_clone")) ?? false;
    sourceLanguageRecognition = (await loaded.get<boolean>("source_language_recognition")) ?? false;
    qwenApiKey = (await loaded.get<string>("qwen_api_key")) ?? "";
    qwenModel =
      (await loaded.get<string>("qwen_model")) ?? "qwen3.8-livetranslate-flash-realtime";
    appId = (await loaded.get<string>("app_id")) ?? "";
    doubaoAppKey =
      (await loaded.get<string>("doubao_app_key")) ||
      (await loaded.get<string>("doubao_api_key")) ||
      "";
    inputDevice = (await loaded.get<string>("input_device_name")) ?? "";
    outputDevice = (await loaded.get<string>("output_device_name")) ?? "";
    glossaryTerms = normalizeGlossaryTerms(await loaded.get("glossary"));
    settingsReady = true;
  }

  async function persistSettings() {
    // 必须在首个 await 前读取全部响应式字段，确保 $effect 能追踪配置变化。
    const snapshot = {
      model,
      mode,
      source_language: sourceLanguage,
      target_language: targetLanguage,
      multi_speaker_voice_clone: multiSpeakerVoiceClone,
      source_language_recognition: sourceLanguageRecognition,
      qwen_api_key: qwenApiKey,
      qwen_model: qwenModel,
      app_id: appId,
      doubao_app_key: doubaoAppKey,
      input_device_name: inputDevice,
      output_device_name: outputDevice,
      glossary: glossaryTermsForStorage(),
    };
    if (!settingsReady || !store) return;
    for (const [key, value] of Object.entries(snapshot)) {
      await store.set(key, value);
    }
    await store.delete("voice");
    await store.delete("doubao_api_key");
    await store.delete("doubao_resource_id");
    await store.save();
  }

  async function start() {
    if (!selectedProviderConfigured) {
      pushStatus(`❌ ${providerConfigurationHint}`);
      return;
    }
    if (requiresVirtualAudioDriver && !driverInstalled) {
      driverAlertOpen = true;
      return;
    }
    if (glossaryValidationIssue) {
      pushStatus(`❌ ${glossaryValidationMessage}`);
      openGlossaryDialog();
      focusGlossaryIssue(glossaryValidationIssue);
      return;
    }
    if (!canStart) return;
    const generation = ++sessionGeneration;
    backgroundFinalizing = false;
    lastError = "";
    sourceTranscript = createTranscriptState();
    translationTranscript = createTranscriptState();
    statusLines = [];
    try {
      running = true;
      pushStatus("正在启动翻译会话…");
      await startSession(
        {
          model,
          mode,
          source_language: sourceLanguage,
          target_language: targetLanguage,
          input_device: inputDevice || null,
          output_device: outputDevice || null,
          ...(isQwen
            ? {
                voice_clone_frequency: multiSpeakerVoiceClone ? "always" : "once",
                source_language_recognition: sourceLanguageRecognition,
              }
            : {}),
          audio_enabled: true,
          qwen_api_key: qwenApiKey.trim(),
          qwen_model: qwenModel.trim(),
          app_id: appId.trim(),
          doubao_app_key: doubaoAppKey.trim(),
          glossary: glossaryTermsForSession(),
        },
        (event) => {
          // 新会话启动后，忽略仍在后台收尾的旧会话事件。
          if (generation === sessionGeneration) handleTranslatorEvent(event);
        },
      );
    } catch (error) {
      running = false;
      lastError = String(error);
      pushStatus(`❌ ${String(error)}`);
      await restoreSystemAudioTranslation("启动失败，系统默认音频设备已恢复");
    }
  }

  function stop() {
    if (!running || stopping) return;
    backgroundFinalizing = true;
    const backgroundStop = stopSession()
      .then(() => pushStatus("后台收尾完成"))
      .catch((error) => {
        lastError = String(error);
        pushStatus(`❌ 后台收尾失败：${String(error)}`);
      })
      .finally(() => {
        backgroundFinalizing = false;
      });

    // 停止采集和播放由后端立即响应；界面不等待网络及设备收尾。
    running = false;
    pushStatus("翻译已停止，正在后台收尾（最多 3 秒）…");
    void (async () => {
      await restoreSystemAudioTranslation("已停止翻译，系统默认音频设备已恢复");
      await backgroundStop;
    })();
  }

  $effect(() => {
    void (async () => {
      try {
        await loadSettings();
        await loadSystemAudioRestoreStatus();
      } catch (error) {
        lastError = String(error);
        driverMessage = String(error);
        driverAlertOpen = true;
      } finally {
        loading = false;
      }
      // 设备枚举在某些驱动异常时可能阻塞，不应连同服务配置一起禁用。
      await refreshDevices();
    })();
  });

  $effect(() => {
    void persistSettings();
  });

  $effect(() => {
    const normalizedSource = normalizeLanguageForModel(
      sourceLanguage,
      DEFAULT_SOURCE_LANGUAGE,
      model,
    );
    const normalizedTarget = normalizeLanguageForModel(
      targetLanguage,
      DEFAULT_TARGET_LANGUAGE,
      model,
    );
    if (sourceLanguage !== normalizedSource) sourceLanguage = normalizedSource;
    if (targetLanguage !== normalizedTarget) targetLanguage = normalizedTarget;
  });


</script>

<svelte:window
  onkeydown={(event) => {
    if (glossaryDialogOpen && event.key === "Escape") closeGlossaryDialog();
    if (systemAudioConfirmOpen && event.key === "Escape") closeSystemAudioConfirm();
    if (systemAudioRestoreAlertOpen && event.key === "Escape") closeSystemAudioRestoreAlert();
    if (driverAlertOpen && event.key === "Escape") closeDriverAlert();
    if (logMenuOpen && event.key === "Escape") closeLogMenu();
  }}
/>

<main class="app-shell">
  <div class="window-drag-strip" data-tauri-drag-region="true" aria-hidden="true"></div>

  <header class="app-topbar" data-tauri-drag-region="true">
    <div class="app-title">
      <span class="eyebrow">星译</span>
      <h1>实时语音翻译</h1>
    </div>

    <div class="topbar-actions">
      <div class="log-menu" class:open={logMenuOpen}>
        {#if logMenuOpen}
          <button
            class="log-menu-scrim"
            type="button"
            aria-label="收起 log"
            onclick={closeLogMenu}
          ></button>
        {/if}

        <button
          class="log-trigger"
          type="button"
          aria-haspopup="dialog"
          aria-expanded={logMenuOpen}
          onclick={toggleLogMenu}
        >
          <span class="log-status-dot" class:running></span>
          <span class="log-trigger-copy">
            <span>log</span>
            <strong>{statusLines.length} 条</strong>
          </span>
          <span class="log-chevron" aria-hidden="true">⌄</span>
        </button>

        {#if logMenuOpen}
          <div class="log-dropdown" aria-label="log" role="dialog">
            <div class="log-dropdown-header">
              <div>
                <p class="eyebrow">log</p>
                <h2>运行状态</h2>
              </div>
              <span class:running class="log-state-pill">{stopping ? "正在停止" : running ? "运行中" : "已停止"}</span>
            </div>

            <div class="log-list">
              {#if statusLines.length === 0}
                <p class="empty">尚未启动会话。</p>
              {:else}
                {#each statusLines as line}
                  <p>{line}</p>
                {/each}
              {/if}
            </div>
          </div>
        {/if}
      </div>

      <div class="local-mode-badge" aria-label="本地配置，官方服务直连">
        <span class="local-status-dot"></span>
        <span>本地配置 · 官方直连</span>
      </div>
    </div>
  </header>

  {#if driverAlertOpen && !driverInstalled}
    <div class="driver-alert-layer" role="presentation">
      <button
        class="driver-alert-scrim"
        type="button"
        aria-label="关闭驱动提醒"
        onclick={closeDriverAlert}
      ></button>
      <div class="driver-alert" role="dialog" aria-label="音频驱动未就绪">
        <p class="eyebrow">音频驱动</p>
        <h2>音频驱动未就绪</h2>
        <p>{driverMessage}</p>
        <div class="driver-alert-actions">
          <button type="button" onclick={closeDriverAlert}>知道了</button>
          <button class="primary" type="button" onclick={() => void refreshDevices()}>
            刷新设备
          </button>
        </div>
      </div>
    </div>
  {/if}

  {#if systemAudioConfirmOpen}
    <div class="driver-alert-layer" role="presentation">
      <button
        class="driver-alert-scrim"
        type="button"
        aria-label="取消系统音频翻译"
        disabled={systemAudioBusy}
        onclick={closeSystemAudioConfirm}
      ></button>
      <div class="driver-alert system-audio-confirm" role="dialog" aria-label="开启系统音频翻译确认">
        <p class="eyebrow">系统音频翻译</p>
        <h2>开启系统音频翻译？</h2>
        <p>{SYSTEM_AUDIO_CONFIRM_MESSAGE}</p>
        <p class="system-audio-target">{systemAudioTarget}</p>
        <div class="driver-alert-actions">
          <button type="button" disabled={systemAudioBusy} onclick={closeSystemAudioConfirm}>
            取消
          </button>
          <button
            class="primary"
            type="button"
            disabled={systemAudioBusy}
            onclick={() => void confirmSystemAudioTranslation()}
          >
            继续
          </button>
        </div>
      </div>
    </div>
  {/if}

  {#if systemAudioRestoreAlertOpen}
    <div class="driver-alert-layer" role="presentation">
      <button
        class="driver-alert-scrim"
        type="button"
        aria-label="关闭恢复失败提示"
        onclick={closeSystemAudioRestoreAlert}
      ></button>
      <div class="driver-alert" role="dialog" aria-label="恢复系统默认音频设备失败">
        <p class="eyebrow">系统音频翻译</p>
        <h2>恢复系统默认音频设备失败</h2>
        <p>{systemAudioRestoreAlertMessage}</p>
        <div class="driver-alert-actions">
          <button type="button" onclick={closeSystemAudioRestoreAlert}>知道了</button>
        </div>
      </div>
    </div>
  {/if}

  {#if glossaryDialogOpen}
    <div class="glossary-page-layer" role="presentation">
      <button
        class="glossary-page-scrim"
        type="button"
        aria-label="关闭术语表"
        onclick={closeGlossaryDialog}
      ></button>

      <div
        bind:this={glossaryDialogElement}
        class="glossary-page"
        class:has-terms={glossaryTerms.length > 0}
        role="dialog"
        aria-modal="true"
        aria-labelledby="glossary-page-title"
        tabindex="-1"
        onkeydown={handleGlossaryDialogKeydown}
      >
        <header class="glossary-page-header">
          <div>
            <p class="eyebrow">术语增强</p>
            <h2 id="glossary-page-title">固定译名</h2>
            <p>把容易听错、译错的词指定成你想要的写法。</p>
          </div>
          <button class="glossary-close-button" type="button" onclick={closeGlossaryDialog}>
            完成
          </button>
        </header>

        <div class="glossary-page-tools compact">
          <div class="glossary-session-preview" class:has-issue={glossaryIssueCount > 0}>
            <div>
              <strong>{glossaryTerms.length === 0 ? "先添加一条常用术语" : glossarySummaryText()}</strong>
              <span>{glossarySessionPreview} {glossaryCapabilityHint}</span>
            </div>
            {#if glossaryIssueCount > 0}
              <button type="button" onclick={focusFirstGlossaryAttention}>处理问题</button>
            {/if}
          </div>

          <section class="glossary-quick-add" aria-label="快速新增术语">
            <div class="glossary-quick-fields">
              <label>
                <span>听到这个词</span>
                <input
                  bind:value={glossaryQuickSource}
                  placeholder="例如：星译"
                  disabled={glossaryEditingDisabled}
                  onkeydown={handleGlossaryQuickKeydown}
                />
              </label>
              <label>
                <span>译成这样</span>
                <input
                  bind:value={glossaryQuickTarget}
                  placeholder="例如：Xingyi"
                  disabled={glossaryEditingDisabled}
                  onkeydown={handleGlossaryQuickKeydown}
                />
              </label>
              <button
                class="primary"
                type="button"
                disabled={glossaryEditingDisabled}
                onclick={addQuickGlossaryTerm}
              >
                添加
              </button>
            </div>

            <div class="glossary-quick-meta">
              <span>新增到 {glossaryNewDirectionLabel}</span>
              {#if glossaryEditLockReason}
                <span>{glossaryEditLockReason}</span>
              {:else}
                <span>填完后按 Enter 也可添加</span>
              {/if}
              <button
                type="button"
                class:active={glossaryAdvancedToolsOpen}
                aria-expanded={glossaryAdvancedToolsOpen}
                onclick={() => (glossaryAdvancedToolsOpen = !glossaryAdvancedToolsOpen)}
              >
                {glossaryAdvancedToolsOpen ? "收起工具" : "更多工具"}
              </button>
            </div>

            {#if glossaryAdvancedToolsOpen}
              <div class="glossary-advanced-tools">
                <div class="glossary-page-status compact">
                  <span>{enabledGlossaryCount} 条启用</span>
                  <span>{effectiveGlossaryCount} 条本次生效</span>
                  <span>{filteredGlossaryTerms.length} / {glossaryTerms.length} 条显示</span>
                  {#if glossaryInactiveDirectionCount > 0}
                    <span>{glossaryInactiveDirectionCount} 条其他方向本次不使用</span>
                  {/if}
                  {#if glossaryDuplicateCount > 0}
                    <span>{glossaryDuplicateCount} 条重复</span>
                  {/if}
                </div>

                <div class="glossary-tool-row">
                  <button
                    type="button"
                    class:active={glossaryNewCustomDirection}
                    aria-pressed={glossaryNewCustomDirection}
                    disabled={glossaryEditingDisabled}
                    onclick={() => setGlossaryNewCustomDirection(!glossaryNewCustomDirection)}
                  >
                    {glossaryNewCustomDirection ? "使用当前方向" : "自定义新增方向"}
                  </button>
                  <button type="button" disabled={glossaryEditingDisabled} onclick={addExampleGlossaryTerm}>
                    添加示例
                  </button>
                  <button
                    type="button"
                    class:active={glossaryBatchOpen}
                    aria-expanded={glossaryBatchOpen}
                    disabled={glossaryEditingDisabled}
                    onclick={() => (glossaryBatchOpen = !glossaryBatchOpen)}
                  >
                    批量粘贴
                  </button>
                  <button type="button" onclick={copyGlossaryExport}>复制导出</button>
                </div>

                {#if glossaryNewCustomDirection}
                  <div class="glossary-direction-editor">
                    <label>
                      <span>原文语言</span>
                      <select bind:value={glossaryNewSourceLanguage} disabled={glossaryEditingDisabled}>
                        {#each GLOSSARY_LANGUAGE_OPTIONS as item}
                          <option value={item.code}>{item.label}</option>
                        {/each}
                      </select>
                    </label>
                    <label>
                      <span>译文语言</span>
                      <select bind:value={glossaryNewTargetLanguage} disabled={glossaryEditingDisabled}>
                        {#each GLOSSARY_LANGUAGE_OPTIONS as item}
                          <option value={item.code}>{item.label}</option>
                        {/each}
                      </select>
                    </label>
                  </div>
                {/if}

                {#if glossaryBatchOpen}
                  <div class="glossary-batch-panel">
                    <label>
                      <span>从表格粘贴，每行一条：原文 Tab 译文，可附加备注</span>
                      <textarea
                        bind:value={glossaryBatchText}
                        placeholder={`星译\tXingyi\n火山引擎\tVolcengine`}
                        disabled={glossaryEditingDisabled}
                      ></textarea>
                    </label>
                    <div>
                      <button
                        type="button"
                        disabled={glossaryEditingDisabled}
                        onclick={importGlossaryBatch}
                      >
                        导入这些术语
                      </button>
                      {#if glossaryBatchMessage}
                        <span>{glossaryBatchMessage}</span>
                      {/if}
                    </div>
                  </div>
                {/if}
              </div>
            {/if}
          </section>

          {#if glossaryTerms.length > 0 || glossarySearch || glossaryFilter !== "all" || glossaryDirectionFilter !== "all"}
            <div class="glossary-toolbar compact">
              <label class="glossary-search">
                <span>搜索</span>
                <input
                  bind:value={glossarySearch}
                  placeholder="搜索术语"
                  aria-label="搜索术语"
                />
              </label>
              <label class="glossary-direction-filter">
                <span>方向</span>
                <select bind:value={glossaryDirectionFilter} aria-label="按方向筛选术语">
                  <option value="all">全部方向</option>
                  {#each glossaryDirectionFilterOptions as item}
                    <option value={item.value}>{item.label}</option>
                  {/each}
                </select>
              </label>
              <div class="glossary-filter-buttons" aria-label="术语筛选">
                <button
                  type="button"
                  class:active={glossaryFilter === "all"}
                  aria-pressed={glossaryFilter === "all"}
                  onclick={() => (glossaryFilter = "all")}
                >
                  全部
                </button>
                <button
                  type="button"
                  class:active={glossaryFilter === "enabled"}
                  aria-pressed={glossaryFilter === "enabled"}
                  onclick={() => (glossaryFilter = "enabled")}
                >
                  启用
                </button>
                <button
                  type="button"
                  class:active={glossaryFilter === "disabled"}
                  aria-pressed={glossaryFilter === "disabled"}
                  onclick={() => (glossaryFilter = "disabled")}
                >
                  停用
                </button>
                <button
                  type="button"
                  class:active={glossaryFilter === "issues"}
                  aria-pressed={glossaryFilter === "issues"}
                  onclick={() => (glossaryFilter = "issues")}
                >
                  有问题
                </button>
              </div>
            </div>
          {/if}
        </div>

        {#if glossaryValidationIssue}
          <button
            class="hint glossary-warning glossary-warning-button"
            type="button"
            onclick={focusFirstGlossaryAttention}
          >
            {glossaryValidationMessage}
          </button>
        {/if}

        {#if glossaryUndoDelete}
          <div class="glossary-undo" role="status">
            <span>已删除术语「{glossaryUndoDelete.term.source || "未命名"}」</span>
            <button type="button" onclick={undoRemoveGlossaryTerm}>撤销</button>
          </div>
        {/if}

        {#if glossaryTerms.length > 0}
          <div class="glossary-page-body">
            {#if filteredGlossaryTerms.length === 0}
            <div class="glossary-empty-panel glossary-empty-filtered">
              <p class="eyebrow">没有匹配项</p>
              <h3>当前筛选下没有术语</h3>
              <p>清空搜索、方向和状态筛选，查看完整术语列表。</p>
              <button type="button" onclick={clearGlossaryFilters}>
                清空筛选
              </button>
            </div>
            {:else}
            <div class="glossary-list">
              <div class="glossary-list-head" aria-hidden="true">
                <span>状态</span>
                <span>原文 / 识别词</span>
                <span>希望译成</span>
                <span>方向</span>
                <span>操作</span>
              </div>
              {#each filteredGlossaryTerms as term (term.id)}
                {@const validationIssue = glossaryTermValidationIssue(term)}
                {@const duplicateIssue = glossaryDuplicateIssue(term)}
                {@const inactiveDirection = glossaryTermIsInactiveForCurrentDirection(term)}
                <div
                  class="glossary-term-row"
                  class:disabled={!term.enabled}
                  class:has-issue={Boolean(validationIssue)}
                  class:has-warning={Boolean(duplicateIssue && !validationIssue)}
                  class:inactive-direction={Boolean(
                    inactiveDirection && !validationIssue && !duplicateIssue,
                  )}
                >
                  <label class="checkbox-row glossary-enable">
                    <input
                      type="checkbox"
                      checked={term.enabled}
                      disabled={glossaryEditingDisabled}
                      onchange={(event) =>
                        updateGlossaryTerm(term.id, { enabled: checkedValue(event) })}
                    />
                    <span>{term.enabled ? "启用" : "停用"}</span>
                  </label>

                  <label class="glossary-cell">
                    <span>原文 / 识别词</span>
                    <input
                      class:field-error={validationIssue?.field === "source"}
                      data-glossary-source={term.id}
                      aria-invalid={validationIssue?.field === "source"}
                      aria-describedby={validationIssue ? `glossary-${term.id}-issue` : undefined}
                      value={term.source}
                      placeholder="例如：星译"
                      disabled={glossaryEditingDisabled}
                      oninput={(event) =>
                        updateGlossaryTerm(term.id, { source: inputValue(event) })}
                    />
                  </label>

                  <label class="glossary-cell">
                    <span>指定译文</span>
                    <input
                      class:field-error={validationIssue?.field === "target"}
                      data-glossary-target={term.id}
                      aria-invalid={validationIssue?.field === "target"}
                      aria-describedby={validationIssue ? `glossary-${term.id}-issue` : undefined}
                      value={term.target}
                      placeholder="例如：Xingyi"
                      disabled={glossaryEditingDisabled}
                      oninput={(event) =>
                        updateGlossaryTerm(term.id, { target: inputValue(event) })}
                      onkeydown={handleGlossaryTargetKeydown}
                    />
                  </label>

                  <div class="glossary-direction-cell">
                    <span>{glossaryDirectionLabel(term)}</span>
                    {#if inactiveDirection}
                      <small>本次不生效</small>
                    {:else if validationIssue}
                      <small>补全后本次可生效</small>
                    {:else if !term.enabled}
                      <small>停用中</small>
                    {:else}
                      <small>本次可生效</small>
                    {/if}
                  </div>

                  <div class="glossary-row-actions">
                    <button
                      class="glossary-more-button"
                      type="button"
                      aria-expanded={term.advanced_open}
                      onclick={() => setGlossaryTermAdvancedOpen(term.id, !term.advanced_open)}
                    >
                      {term.advanced_open ? "收起" : "更多"}
                    </button>
                    <button
                      class="glossary-remove-button"
                      type="button"
                      aria-label="删除术语"
                      disabled={glossaryEditingDisabled}
                      onclick={() => removeGlossaryTerm(term.id)}
                    >
                      删除
                    </button>
                  </div>

                  {#if validationIssue || duplicateIssue || inactiveDirection}
                    <p
                      id={`glossary-${term.id}-issue`}
                      class="glossary-row-message"
                      class:warning={Boolean(duplicateIssue && !validationIssue)}
                      class:info={Boolean(inactiveDirection && !validationIssue && !duplicateIssue)}
                    >
                      {validationIssue?.message ?? duplicateIssue?.message ?? "其他方向术语已保存，本次会话不使用"}
                      {#if duplicateIssue}
                        <button
                          type="button"
                          onclick={() => focusGlossaryRelatedTerm(duplicateIssue.otherId)}
                        >
                          跳到关联行
                        </button>
                        <button
                          type="button"
                          disabled={glossaryEditingDisabled}
                          onclick={() => removeDuplicateGlossaryTermsKeeping(term.id)}
                        >
                          保留这一条
                        </button>
                      {/if}
                      {#if inactiveDirection && !duplicateIssue}
                        <span>
                          如需本次使用，方向可改为 {glossaryActiveDirections
                            .map((item) => item.label)
                            .join(" 或 ")}。
                        </span>
                      {/if}
                    </p>
                  {/if}

                  {#if term.advanced_open}
                    <div class="glossary-row-advanced">
                      <label>
                        <span>备注</span>
                        <input
                          value={term.note}
                          placeholder="可选，例如客户名、项目名、写法说明"
                          disabled={glossaryEditingDisabled}
                          oninput={(event) =>
                            updateGlossaryTerm(term.id, { note: inputValue(event) })}
                        />
                      </label>
                      <label class="checkbox-row glossary-custom-direction-toggle">
                        <input
                          type="checkbox"
                          checked={term.custom_direction}
                          disabled={glossaryEditingDisabled}
                          onchange={(event) =>
                            toggleGlossaryTermDirection(term, checkedValue(event))}
                        />
                        <span>为这条术语单独设置方向</span>
                      </label>
                      {#if term.custom_direction}
                        <label>
                          <span>原文语言</span>
                          <select
                            value={glossaryTermSourceLanguage(term)}
                            disabled={glossaryEditingDisabled}
                            onchange={(event) =>
                              updateGlossaryTerm(term.id, { source_language: selectValue(event) })}
                          >
                            {#each GLOSSARY_LANGUAGE_OPTIONS as item}
                              <option value={item.code}>{item.label}</option>
                            {/each}
                          </select>
                        </label>
                        <label>
                          <span>译文语言</span>
                          <select
                            value={glossaryTermTargetLanguage(term)}
                            disabled={glossaryEditingDisabled}
                            onchange={(event) =>
                              updateGlossaryTerm(term.id, { target_language: selectValue(event) })}
                          >
                            {#each GLOSSARY_LANGUAGE_OPTIONS as item}
                              <option value={item.code}>{item.label}</option>
                            {/each}
                          </select>
                        </label>
                      {/if}
                    </div>
                  {/if}
                </div>
              {/each}
            </div>
            {/if}
          </div>
        {/if}
      </div>
    </div>
  {/if}

  <div class="left-column">
    <aside class="control-panel">
      <section class="panel-section">
        <label>
          <span>模式</span>
          <select bind:value={mode} disabled={running || loading || systemAudioEnabled}>
            {#each MODES as item}
              <option value={item.value}>{item.label}</option>
            {/each}
          </select>
        </label>
        <p class="hint">{selectedMode?.help}</p>

        <label>
          <span>模型</span>
          <select bind:value={model} disabled={running || loading}>
            <option value="qwen">模型一 Qwen（当前推荐）</option>
            <option value="doubao">模型二 豆包</option>
          </select>
        </label>
      </section>

      <section class="panel-section provider-section" aria-labelledby="provider-settings-title">
        <div class="device-heading">
          <div>
            <h2 id="provider-settings-title">官方服务配置</h2>
            <p>配置仅保存在本机，启动时直连官方服务</p>
          </div>
        </div>
        {#if isQwen}
          <label>
            <span>Qwen API Key</span>
            <input
              type="password"
              bind:value={qwenApiKey}
              disabled={running || loading}
              placeholder="DashScope API Key"
              autocomplete="off"
              spellcheck="false"
            />
          </label>
          <label>
            <span>Qwen 模型</span>
            <input bind:value={qwenModel} disabled={running || loading} spellcheck="false" />
          </label>
        {:else}
          <label>
            <span>App ID</span>
            <input
              bind:value={appId}
              disabled={running || loading}
              placeholder="火山引擎 App ID"
              autocomplete="off"
              spellcheck="false"
            />
          </label>
          <label>
            <span>豆包 App Key</span>
            <input
              type="password"
              bind:value={doubaoAppKey}
              disabled={running || loading}
              placeholder="火山引擎 App Key"
              autocomplete="off"
              spellcheck="false"
            />
          </label>
        {/if}
        <p class="hint">修改后自动保存。密钥仅通过官方 WebSocket 鉴权头发送。</p>
      </section>

      <section class="panel-section device-section" aria-labelledby="audio-device-title">
        <div class="device-heading">
          <div>
            <h2 id="audio-device-title">音频设备</h2>
            <p>{deviceRequirementSummary}</p>
          </div>
          <button
            class="refresh-device-button"
            type="button"
            disabled={running || loading}
            onclick={refreshDevices}
          >
            刷新
          </button>
        </div>

        <div class="device-fields">
          {#if needsInput}
            <label class="device-field">
              <span>麦克风</span>
              <select bind:value={inputDevice} disabled={running || loading}>
                <option value="">请选择麦克风</option>
                {#each inputDevices as device (device.id)}
                  <option value={device.name}>{device.name}</option>
                {/each}
              </select>
            </label>
          {/if}

          {#if needsOutput}
            <label class="device-field">
              <span>扬声器</span>
              <select bind:value={outputDevice} disabled={running || loading}>
                <option value="">请选择扬声器</option>
                {#each outputDevices as device (device.id)}
                  <option value={device.name}>{device.name}</option>
                {/each}
              </select>
            </label>
          {/if}

          {#if !needsInput && !needsOutput}
            <p class="device-empty">当前模式无需选择音频设备。</p>
          {/if}
        </div>

        <div class="system-audio-card" class:enabled={systemAudioEnabled}>
          <div class="system-audio-copy">
            <div class="system-audio-title">
              <strong>系统音频翻译</strong>
              <span>可选</span>
            </div>
            <span>{systemAudioHint}</span>
          </div>
          <button
            class="system-audio-toggle"
            class:enabled={systemAudioEnabled}
            type="button"
            disabled={!canToggleSystemAudio}
            aria-pressed={systemAudioEnabled}
            aria-label={systemAudioButtonLabel}
            onclick={toggleSystemAudioTranslation}
          >
            {systemAudioEnabled ? "关闭" : "开启"}
          </button>
        </div>
      </section>

      <section class="panel-section grid-two">
        <label>
          <span>母语</span>
          <select bind:value={sourceLanguage} disabled={running || loading}>
            {#each languageOptions as item}
              <option value={item.code}>{item.label}</option>
            {/each}
          </select>
        </label>
        <label>
          <span>外语</span>
          <select bind:value={targetLanguage} disabled={running || loading}>
            {#each languageOptions as item}
              <option value={item.code}>{item.label}</option>
            {/each}
          </select>
        </label>
        {#if isQwen}
          <label class="checkbox-row full-width">
            <input
              type="checkbox"
              bind:checked={multiSpeakerVoiceClone}
              disabled={running}
            />
            <span>多人音色克隆</span>
          </label>
          <label class="checkbox-row full-width">
            <input
              type="checkbox"
              bind:checked={sourceLanguageRecognition}
              disabled={running}
            />
            <span>源语言识别</span>
          </label>
        {/if}
      </section>

      <section class="panel-section glossary-launch-section" aria-labelledby="glossary-launch-title">
        <button
          class="glossary-launch-card"
          class:has-issue={glossaryIssueCount > 0}
          type="button"
          aria-haspopup="dialog"
          aria-expanded={glossaryDialogOpen}
          onclick={(event) => openGlossaryDialog(event)}
        >
          <span class="glossary-launch-copy">
            <strong id="glossary-launch-title">术语表</strong>
            <span>{glossaryLaunchSummary}</span>
          </span>
          <span class="glossary-launch-action">配置</span>
        </button>

        {#if glossaryValidationMessage}
          <p class="hint glossary-warning">{glossaryValidationMessage}</p>
        {/if}
      </section>
    </aside>

    <section class="session-dock" aria-label="会话控制">
      <button
        class="session-action"
        class:running
        type="button"
        aria-label={sessionActionLabel}
        aria-busy={stopping}
        disabled={stopping || (running ? false : !hasStartConfiguration)}
        onclick={() => void (running ? stop() : start())}
      >
        <span class="session-action-icon" aria-hidden="true">
          {#if running || stopping}
            <span class="session-stop-icon"></span>
          {:else}
            <span class="session-play-icon"></span>
          {/if}
        </span>
        <span class="session-action-copy">
          <strong>{sessionActionLabel}</strong>
          <span>{sessionActionHint}</span>
        </span>
      </button>
    </section>
  </div>

  <section class="workspace">
    <div class="transcripts">
      <article class="transcript-card">
        <header>
          <h2>源文</h2>
          <span>{sourceTranscript.lines.length} 条</span>
        </header>
        <div class="transcript-body">
          {#if sourceTranscript.lines.length === 0}
            <p class="empty">等待源文流式输出…</p>
          {:else}
            {#each sourceTranscript.lines as line}
              <p>{line}</p>
            {/each}
          {/if}
        </div>
      </article>

      <article class="transcript-card accent-card">
        <header>
          <h2>译文</h2>
          <span>{translationTranscript.lines.length} 条</span>
        </header>
        <div class="transcript-body">
          {#if translationTranscript.lines.length === 0}
            <p class="empty">等待译文流式输出…</p>
          {:else}
            {#each translationTranscript.lines as line}
              <p>{line}</p>
            {/each}
          {/if}
        </div>
      </article>
    </div>
  </section>
</main>
