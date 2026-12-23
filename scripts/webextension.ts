// Build from the same allowlist that AMO reviewers receive. The standalone archive
// has only the Firefox packager, so keep its original script and omit Safari's.
import { cp, mkdir, mkdtemp, rm, symlink } from "node:fs/promises"
import path from "node:path"
import { tmpdir } from "node:os"
import { FIREFOX_SOURCE_FILES } from "./check-artifacts.ts"
import { packageFirefox as build } from "./package-firefox.ts"

const root = path.resolve(import.meta.dir, "..")

export async function packageFirefox(at = root, options: Parameters<typeof build>[1] = {}) {
  const src = await mkdtemp(path.join(tmpdir(), "browse-amo-"))
  try {
    await Promise.all(FIREFOX_SOURCE_FILES.map(async (file) => {
      const dest = path.join(src, file)
      await mkdir(path.dirname(dest), { recursive: true })
      if (file === "package.json") {
        const pkg = await Bun.file(path.join(at, file)).json()
        delete pkg.scripts["build:safari"]
        pkg.scripts["build:firefox"] = "bun scripts/package-firefox.ts"
        await Bun.write(dest, JSON.stringify(pkg, null, 2) + "\n")
      } else {
        await cp(path.join(at, file), dest)
      }
    }))
    await symlink(path.join(at, "node_modules"), path.join(src, "node_modules"), "junction")
    return await build(src, { distDir: path.join(at, "dist-firefox"), releaseDir: path.join(at, "release"), ...options })
  } finally {
    await rm(src, { recursive: true, force: true })
  }
}

if (import.meta.main) {
  const { zip, sourceZip } = await packageFirefox()
  console.log(zip)
  console.log(sourceZip)
}
