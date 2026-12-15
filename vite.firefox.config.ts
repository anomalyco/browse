import { defineConfig } from "vite"
import { fileURLToPath } from "node:url"

const ENTRIES = {
  background: {
    entry: "./firefox-ext/src/background.ts",
    fileName: "background-bundle.js",
    name: "opencodeBrowseFirefoxBackground",
  },
  content: {
    entry: "./firefox-ext/src/content/main.ts",
    fileName: "content-bundle.js",
    name: "opencodeBrowseFirefoxContent",
  },
  ui: {
    entry: "./firefox-ext/src/ui.ts",
    fileName: "ui-bundle.js",
    name: "opencodeBrowseFirefoxUi",
  },
} as const

type EntryKey = keyof typeof ENTRIES

const rawEntry = (process.env.BROWSE_FF_ENTRY ?? "background") as EntryKey
const selected = ENTRIES[rawEntry] ?? ENTRIES.background
const outDir = process.env.BROWSE_FF_OUT_DIR || "dist-firefox"

// Builds readable, unminified classic IIFE bundles (and ui.css from @opencode/ui tokens) for Firefox MV2.
export default defineConfig({
  root: fileURLToPath(new URL(".", import.meta.url)),
  publicDir: false,
  build: {
    outDir,
    emptyOutDir: false,
    target: "es2022",
    minify: false,
    cssMinify: false,
    sourcemap: false,
    lib: {
      entry: fileURLToPath(new URL(selected.entry, import.meta.url)),
      formats: ["iife"],
      name: selected.name,
      fileName: () => selected.fileName,
    },
    rollupOptions: {
      output: {
        assetFileNames: (assetInfo) =>
          assetInfo.names?.some((n) => n.endsWith(".css")) ? "ui.css" : "[name][extname]",
      },
    },
  },
})
