import { mount } from "svelte";
import App from "./App.svelte";
import "./app.css";

const platformHint = `${navigator.platform} ${navigator.userAgent}`.toLowerCase();
document.documentElement.dataset.platform = platformHint.includes("win")
  ? "windows"
  : platformHint.includes("mac")
    ? "macos"
    : "other";

const target = document.getElementById("app");
if (!target) throw new Error("missing #app root");

const app = mount(App, { target });

export default app;
