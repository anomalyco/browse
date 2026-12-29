// Regenerates (or checks) the vendored snapshot page scripts in rust/crates/browse-page/js/ using only Bun:
//   bun scripts/gen-snapshot-js.ts [--check] [--injected <path-to-patchright-core>]
//
//   capture.js          from rust/crates/browse-page/js/src/browser-capture.ts (embeds naming)
//   naming.js           from rust/crates/browse-page/js/src/naming.ts
//   injected-script.js  optional, only with --injected or PATCHRIGHT_CORE; vendored from patchright-core@1.63.0
//                       (Apache-2.0, lib/coreBundle.js)
import { readFile, writeFile } from "node:fs/promises"
import path from "node:path"
import { parseArgs } from "node:util"
import { browserCapture } from "../rust/crates/browse-page/js/src/browser-capture.ts"
import { snapshotNamingInBrowser } from "../rust/crates/browse-page/js/src/naming.ts"

const root = path.resolve(import.meta.dir, "..")
const jsRelDir = "rust/crates/browse-page/js"

const lf = (text: string) => text.replace(/\r\n/g, "\n")
const header = (from: string) => `// Generated from ${from} by js/generate.sh. Do not edit.\n`

/** Renders the expected LF-normalized contents of capture.js and naming.js. */
export function renderSnapshotJs(): Record<"capture.js" | "naming.js", string> {
  return {
    "capture.js":
      header(`${jsRelDir}/src/browser-capture.ts`) +
      lf(browserCapture.toString().replace(/^function anonymous\(/, "function capture(")) +
      "\n",
    "naming.js": header(`${jsRelDir}/src/naming.ts`) + "(" + lf(snapshotNamingInBrowser.toString()) + ")\n",
  }
}

/** Reports any drift between rust/crates/browse-page/js/src/*.ts and the committed capture.js / naming.js. */
export async function snapshotJsProblems(at = root): Promise<string[]> {
  const expected = renderSnapshotJs()
  const problems: string[] = []
  for (const [name, content] of Object.entries(expected)) {
    const rel = `${jsRelDir}/${name}`
    let actual: string
    try {
      actual = lf(await readFile(path.join(at, rel), "utf8"))
    } catch {
      problems.push(`${rel} is missing (run rust/crates/browse-page/js/generate.sh)`)
      continue
    }
    if (actual !== content) {
      problems.push(`${rel} is out of date with ${jsRelDir}/src/ (run rust/crates/browse-page/js/generate.sh)`)
    }
  }
  return problems
}

async function renderInjectedScript(patchrightDir: string): Promise<string> {
  const pkg = JSON.parse(await readFile(path.join(patchrightDir, "package.json"), "utf8")) as { version: string }
  const lines = lf(await readFile(path.join(patchrightDir, "lib", "coreBundle.js"), "utf8")).split("\n")
  const line = lines.find((candidate) => candidate.trim().startsWith("source4 = "))?.trim()
  if (!line) throw new Error(`source4 assignment not found in ${path.join(patchrightDir, "lib", "coreBundle.js")}`)
  const source = (0, eval)(line.slice("source4 = ".length, -1)) as string
  if (!source.includes("var InjectedScript = class")) throw new Error("injectedScriptSource not found")
  if (/sourceURL/.test(source)) throw new Error("injectedScriptSource has a sourceURL marker")
  // selectOptions clears with `select.value = undefined`, which selects an option whose value is "undefined" (#762).
  const clearSelect = "    select.value = void 0;\n    selectedOptions.forEach"
  if (source.split(clearSelect).length !== 2) throw new Error("selectOptions clear not found")
  const patched = source.replace(clearSelect, "    select.selectedIndex = -1;\n    selectedOptions.forEach")
  const notice = `/*
 * Playwright InjectedScript, from patchright-core ${pkg.version} (packages/playwright-core/src/generated/injectedScriptSource.ts).
 * Vendored by rust/crates/browse-page/js/generate.sh, which patches selectOptions to clear with selectedIndex. Do not edit.
 *
 * Copyright (c) Microsoft Corporation. Modifications copyright (c) Patchright contributors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */
`
  return notice + patched
}

if (import.meta.main) {
  const { values } = parseArgs({
    options: {
      check: { type: "boolean" },
      injected: { type: "string" },
    },
  })
  const injectedDir = values.injected ?? process.env.PATCHRIGHT_CORE
  const outDir = path.join(root, jsRelDir)

  if (values.check) {
    const problems = await snapshotJsProblems(root)
    if (injectedDir) {
      const expected = lf(await renderInjectedScript(injectedDir))
      const actual = lf(await readFile(path.join(outDir, "injected-script.js"), "utf8"))
      if (actual !== expected) problems.push(`${jsRelDir}/injected-script.js differs from ${injectedDir}`)
    }
    if (problems.length) {
      for (const problem of problems) console.error(`✗ ${problem}`)
      process.exit(1)
    }
    console.log(`✓ ${jsRelDir}/{capture,naming}.js are up to date`)
    process.exit(0)
  }

  for (const [name, content] of Object.entries(renderSnapshotJs())) {
    await writeFile(path.join(outDir, name), content)
  }
  if (injectedDir) {
    await writeFile(path.join(outDir, "injected-script.js"), await renderInjectedScript(injectedDir))
  }
}
