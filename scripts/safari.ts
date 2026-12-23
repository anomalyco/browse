import { $ } from "bun"
import { cp, mkdir, rm } from "node:fs/promises"
import path from "node:path"
import { parseArgs } from "node:util"
import { buildHelpersBundle } from "./package-firefox.ts"
import { applyManifestVersion } from "./version.ts"

const root = path.resolve(import.meta.dir, "..")
const output = path.join(root, "dist-safari")
const app = "BrowseSafari"
const bundle = "ly.anoma.browse.safari"

export async function stageSafari(dist = path.join(output, "extension")) {
  await rm(dist, { recursive: true, force: true })
  await mkdir(path.join(dist, "icons"), { recursive: true })
  const src = path.join(root, "firefox-ext")
  const manifest = await Bun.file(path.join(src, "manifest.json")).json()
  applyManifestVersion(manifest, (await Bun.file(path.join(root, "cli/package.json")).json()).version)
  delete manifest.browser_specific_settings
  delete manifest.options_ui.open_in_tab
  for (const script of manifest.content_scripts) delete script.match_about_blank
  manifest.description = "Share Safari tabs with your coding agent through the local browse relay."
  await Bun.write(path.join(dist, "manifest.json"), JSON.stringify(manifest, null, 2) + "\n")
  for (const icon of Object.values<string>(manifest.icons)) {
    await cp(path.join(root, "public", icon), path.join(dist, icon))
  }
  for (const entry of ["background", "content", "ui"]) {
    await $`bunx vite build -c scripts/safari.vite.ts`
      .cwd(root)
      .env({ ...process.env, BROWSE_FF_ENTRY: entry, BROWSE_FF_OUT_DIR: dist })
      .quiet()
  }

  const helpers = await buildHelpersBundle()
  const webkit = helpers.replace('browserName: "firefox"', 'browserName: "webkit"')
  if (helpers === webkit) throw new Error("Missing InjectedScript browser name")
  await Bun.write(path.join(dist, "helpers-bundle.js"), webkit)

  for (const file of ["popup.html", "options.html", "ui-bundle.js"]) {
    const text = await Bun.file(path.join(file.endsWith(".html") ? src : dist, file)).text()
    await Bun.write(path.join(dist, file), text
      .replaceAll("browse firefox --webext", "browse pair")
      .replaceAll("Firefox", "Safari")
      .replace(/Drives Safari over .*?\n/, "Drives only tabs created by browse or shared in Safari.\n"))
  }
  return dist
}

async function buildApp(extension: string) {
  const project = path.join(output, app, `${app}.xcodeproj`)
  const derived = path.join(output, "DerivedData")
  await $`xcrun safari-web-extension-packager ${extension} --project-location ${output} --app-name ${app} --bundle-identifier ${bundle} --macos-only --swift --no-open --no-prompt --force`
  // Xcode 27 substitutes the product name for the last segment of the app ID
  // but keeps the requested prefix for both the appex and ViewController.
  const xcproj = path.join(project, "project.xcproj")
  const settings = (await Bun.file(xcproj).exists()) ? xcproj : path.join(project, "project.pbxproj")
  const config = await Bun.file(settings).text()
  await Bun.write(settings, config.replaceAll("ly.anoma.browse.BrowseSafari", bundle))
  await $`xcodebuild -quiet -project ${project} -scheme ${app} -configuration Debug -destination "platform=macOS,arch=${process.arch === "arm64" ? "arm64" : "x86_64"}" -derivedDataPath ${derived} CODE_SIGN_IDENTITY=- CODE_SIGNING_REQUIRED=NO build`

  const built = path.join(derived, "Build/Products/Debug", `${app}.app`)
  const plugin = path.join(built, "Contents/PlugIns", `${app} Extension.appex`)
  for (const [product, expected] of [[built, bundle], [plugin, `${bundle}.Extension`]] as const) {
    const plist = path.join(product, "Contents/Info.plist")
    const id = (await $`plutil -extract CFBundleIdentifier raw ${plist}`.quiet().text()).trim()
    if (id !== expected) throw new Error(`${product}: expected ${expected}, got ${id}`)
    console.log(`${id}: ${product}`)
  }
}

if (import.meta.main) {
  const { values } = parseArgs({ options: { "extension-only": { type: "boolean" } } })
  if (process.platform !== "darwin" && !values["extension-only"]) {
    throw new Error("The Safari wrapper requires macOS and Xcode. Use --extension-only to stage the extension.")
  }
  const dist = await stageSafari()
  console.log(dist)
  if (!values["extension-only"]) await buildApp(dist)
}
