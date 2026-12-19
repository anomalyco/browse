// Global helpers injected by `helpers-bundle.js` into Firefox content-script worlds.
declare global {
  var __browseFfextHelpersVersion: string | undefined
  var __browseFfextCreateHelpers: (() => Record<string, unknown>) | undefined
  var __browseFfextPackaged: Readonly<Record<string, (...args: unknown[]) => unknown>> | undefined
  var __browseFfextInstallInjected: ((helpers: Record<string, unknown>, frameSeq: number) => boolean) | undefined
}

export {}