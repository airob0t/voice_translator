import { readFileSync } from "node:fs";

const uiRoot = new URL("../", import.meta.url);
const css = readFileSync(new URL("src/app.css", uiRoot), "utf8");
const main = readFileSync(new URL("src/main.ts", uiRoot), "utf8");
const tauriConfig = JSON.parse(
  readFileSync(new URL("../src-tauri/tauri.conf.json", uiRoot), "utf8"),
);

const failures = [];

function expectContract(name, condition, detail) {
  if (!condition) failures.push(`${name}: ${detail}`);
}

expectContract(
  "main layout stays double-column",
  /grid-template-columns:\s*minmax\(300px,\s*clamp\(320px,\s*28vw,\s*360px\)\)\s*minmax\(0,\s*1fr\);/.test(
    css,
  ),
  "expected the app shell to keep the left control column plus right workspace column",
);

expectContract(
  "medium density scaling",
  /@media\s*\(\s*max-width:\s*1400px\s*\)\s*and\s*\(\s*min-width:\s*1281px\s*\)[\s\S]*?:root\s*{[\s\S]*?--field-min-height:\s*54px;[\s\S]*?--control-field-min-height:\s*50px;[\s\S]*?--button-min-height:\s*42px;/.test(
    css,
  ),
  "expected medium Windows-scale widths to reduce component density without changing layout",
);

expectContract(
  "no structural width breakpoints",
  !/@media\s*\(\s*max-width:\s*(?:1280|900|760|700|680)px\s*\)/.test(css) &&
    !/@container\s*\(\s*max-width:/.test(css),
  "expected width adaptation to avoid single-column/topbar/form structural breakpoints",
);

expectContract(
  "transcripts stay double-column",
  /\.transcripts\s*{[\s\S]*?grid-template-columns:\s*1fr\s+1fr;/.test(css),
  "expected source and translation transcript panels to remain two columns",
);

expectContract(
  "compact height mode",
  /@media\s*\(\s*max-height:\s*820px\s*\)/.test(css) &&
    css.includes("--field-min-height: 48px") &&
    css.includes("--button-min-height: 40px"),
  "expected low-height windows to reduce field and button heights",
);

expectContract(
  "topbar actions stay horizontal",
  /\.topbar-actions\s*{[\s\S]*?flex-wrap:\s*nowrap;[\s\S]*?width:\s*min\(100%,\s*466px\);/.test(
    css,
  ) &&
    /\.log-menu\s*{[\s\S]*?flex:\s*0 0 96px;/.test(css) &&
    /\.local-mode-badge\s*{[\s\S]*?display:\s*inline-flex;[\s\S]*?white-space:\s*nowrap;/.test(css),
  "expected the local-mode badge and log controls to remain in one horizontal row",
);

expectContract(
  "dark select contrast",
  /--native-option-bg:\s*#[0-9a-fA-F]{6};/.test(css) &&
    /--native-option-text:\s*#[0-9a-fA-F]{6};/.test(css) &&
    /select option\s*{[\s\S]*?background:\s*var\(--native-option-bg\);[\s\S]*?color:\s*var\(--native-option-text\);/.test(
      css,
    ) &&
    /select option:checked\s*{[\s\S]*?background:\s*var\(--native-option-selected-bg\);[\s\S]*?color:\s*var\(--native-option-selected-text\);/.test(
      css,
    ),
  "expected native select options to use explicit high-contrast colors in dark mode",
);

expectContract(
  "local mode badge stays readable",
  /\.local-mode-badge\s*{[\s\S]*?min-height:\s*42px;[\s\S]*?white-space:\s*nowrap;/.test(css),
  "expected the local-mode badge to remain readable in the topbar",
);

expectContract(
  "platform titlebar variable",
  /document\.documentElement\.dataset\.platform/.test(main) &&
    /html\[data-platform="windows"\]\s*{[\s\S]*?--titlebar-overlay-height:\s*0px;/.test(css),
  "expected Windows to avoid macOS titlebar overlay padding",
);

const firstWindow = tauriConfig.app?.windows?.[0] ?? {};
expectContract(
  "default window size",
  firstWindow.width >= 1280 && firstWindow.height >= 820,
  `expected default window at least 1280x820, got ${firstWindow.width}x${firstWindow.height}`,
);

expectContract(
  "high-scale minimum window",
  firstWindow.minWidth <= 640 && firstWindow.minHeight <= 420,
  `expected minimum window to fit 1080p at high scaling, got ${firstWindow.minWidth}x${firstWindow.minHeight}`,
);

if (failures.length > 0) {
  console.error("Responsive layout contract failed:");
  for (const failure of failures) {
    console.error(`- ${failure}`);
  }
  process.exit(1);
}

console.log("Responsive layout contract passed.");
