import path from "node:path"
import { defineConfig } from "vite"
import firefox from "../vite.firefox.config.ts"

// Keep the standalone Firefox reviewer sources unchanged. Only the background
// needs platform bindings; content scripts and the UI use the browser API directly.
const bindings = path.join(import.meta.dirname, "../firefox-ext/src/safari.ts")
export default defineConfig({
  ...firefox,
  resolve: process.env.BROWSE_FF_ENTRY === "background" ? {
    alias: {
      "./browser": bindings,
      "./network": bindings,
      "../../src/shared/connection": bindings,
    },
  } : {},
})
