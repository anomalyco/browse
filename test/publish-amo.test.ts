import { afterEach, describe, expect, test } from "bun:test"
import { createHmac } from "node:crypto"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { buildDeterministicZip } from "../scripts/package-firefox"

const id = "browse@opencode.ai"
const version = "0.5.0"
const addon = `/api/v5/addons/addon/${id}/`
const versions = `${addon}versions/`
const detail = `${versions}${version}/`
const upload = "/api/v5/addons/upload/"
const uuid = "1eb5c982-bab0-4784-a92f-50d4558dfaa7"
const issuer = "user:123456:789"
const secret = "test-secret"
const zip = `browse-firefox-${version}.zip`
const source = `browse-firefox-source-${version}.zip`
const dirs: string[] = []
afterEach(() => {
  for (const dir of dirs.splice(0)) fs.rmSync(dir, { recursive: true, force: true })
})

function archive(files: Record<string, string>) {
  return buildDeterministicZip(Object.entries(files).map(([name, data]) => ({ name, data: Buffer.from(data) })))
}

function fixture() {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-amo-"))
  dirs.push(dir)
  const manifest = JSON.stringify({ version, browser_specific_settings: { gecko: { id } } })
  fs.writeFileSync(path.join(dir, zip), archive({ "manifest.json": manifest }))
  fs.writeFileSync(path.join(dir, source), archive({ "firefox-ext/manifest.json": manifest, "BUILD.md": "bun run build:firefox" }))
  fs.writeFileSync(path.join(dir, "gh"), `#!/bin/sh
[ "$1 $2" = "attestation verify" ] || exit 2
basename "$3" >> "$LOG"
[ "$(basename "$3")" != "$FAIL_FILE" ]
`, { mode: 0o755 })
  return dir
}

function verifyJwt(header: string | null) {
  expect(header).toStartWith("JWT ")
  const [head, body, signature] = header!.slice(4).split(".")
  expect(JSON.parse(Buffer.from(head!, "base64url").toString())).toEqual({ alg: "HS256", typ: "JWT" })
  const claims = JSON.parse(Buffer.from(body!, "base64url").toString())
  expect(claims.iss).toBe(issuer)
  expect(claims.jti).toBeTruthy()
  expect(claims.exp - claims.iat).toBeGreaterThan(0)
  expect(claims.exp - claims.iat).toBeLessThanOrEqual(300)
  expect(signature).toBe(createHmac("sha256", secret).update(`${head}.${body}`).digest("base64url"))
  return claims.jti
}

type Options = {
  first?: boolean
  existing?: boolean
  missingSource?: boolean
  status?: string
  invalid?: boolean
  rejectMetadata?: boolean
  env?: Record<string, string | undefined>
}

async function submit(options: Options = {}, dir = fixture()) {
  const routes: string[] = []
  const tokens = new Set<string>()
  const errors: unknown[] = []
  const log = path.join(dir, "attestations")
  const listing = { guid: id, status: "incomplete", current_version: null }
  const record = { version, channel: "listed", file: { status: options.status ?? "unreviewed" }, source: "https://example.invalid/source.zip" }
  const server = Bun.serve({
    port: 0,
    hostname: "127.0.0.1",
    async fetch(req) {
      const route = `${req.method} ${new URL(req.url).pathname}`
      routes.push(route)
      tokens.add(verifyJwt(req.headers.get("Authorization")))
      if (route === `GET ${addon}`) return Response.json(listing, { status: options.first ? 404 : 200 })
      if (route === `GET ${detail}`) {
        return Response.json(options.missingSource ? { ...record, source: null } : record, { status: options.existing ? 200 : 404 })
      }
      if (route === `GET ${upload}${uuid}/`) {
        return Response.json({
          uuid, processed: true, valid: !options.invalid, version, channel: "listed",
          validation: { messages: [{ message: "bad manifest" }] },
        })
      }
      if (route === "POST /api/v5/addons/addon/") {
        expect(await req.json()).toMatchObject({
          name: { "en-US": "OpenCode Browse" }, summary: { "en-US": expect.any(String) },
          categories: { firefox: ["web-development"] },
          version: { upload: uuid, license: "MIT", compatibility: ["firefox"] },
        })
        if (options.rejectMetadata) return Response.json({ categories: ["Required"] }, { status: 400 })
        return Response.json({ ...listing, version: { ...record, source: null } }, { status: 201 })
      }
      const form = await req.formData()
      const checkFile = async (key: string, name: string) => {
        const file = form.get(key) as File
        expect(file.name).toBe(name)
        expect(Buffer.from(await file.arrayBuffer())).toEqual(fs.readFileSync(path.join(dir, name)))
      }
      if (route === `POST ${upload}`) {
        expect(form.get("channel")).toBe("listed")
        await checkFile("upload", zip)
        return Response.json({ uuid, processed: false, valid: false }, { status: 201 })
      }
      if (route === `POST ${versions}`) {
        expect(form.get("upload")).toBe(uuid)
        expect(form.get("license")).toBe("MIT")
      } else {
        expect(route).toBe(`PATCH ${detail}`)
      }
      await checkFile("source", source)
      return Response.json(record)
    },
    error(error) {
      errors.push(error)
      return Response.json({}, { status: 500 })
    },
  })
  try {
    const child = Bun.spawn(["bash", ".github/release/publish-amo.sh", dir], {
      cwd: path.resolve(import.meta.dir, ".."),
      env: {
        PATH: `${dir}:${process.env.PATH}`, LOG: log, GITHUB_REPOSITORY: "anomalyco/browse",
        AMO_API_BASE: `http://127.0.0.1:${server.port}`, BROWSE_VERSION: version,
        AMO_JWT_ISSUER: issuer, AMO_JWT_SECRET: secret, AMO_POLL_SECONDS: "0", ...options.env,
      },
      stdout: "pipe", stderr: "pipe",
    })
    const [code, stdout, stderr] = await Promise.all([child.exited, new Response(child.stdout).text(), new Response(child.stderr).text()])
    if (errors.length) throw errors[0]
    expect(tokens.size).toBe(routes.length)
    expect(stdout + stderr).not.toContain(secret)
    const attested = fs.existsSync(log) ? fs.readFileSync(log, "utf8").trim().split("\n") : []
    return { code, stdout, stderr, routes, attested }
  } finally {
    server.stop(true)
  }
}

describe("listed AMO submission", () => {
  test("first listing: validate, create the desktop listing, then attach source without polling human review", async () => {
    const result = await submit({ first: true, status: "awaiting-review" })
    expect(result.code, result.stderr).toBe(0)
    expect(result.attested).toEqual([zip, source])
    expect(result.routes).toEqual([`GET ${addon}`, `POST ${upload}`, `GET ${upload}${uuid}/`, "POST /api/v5/addons/addon/", `PATCH ${detail}`])
    expect(result.stdout).toContain("awaiting-review")
    expect(result.stdout).toContain("Developer Hub")
  })

  test("update: create a version and attach exactly the attested archive in one multipart request", async () => {
    const result = await submit({ env: { AMO_CHANNEL: "listed" } })
    expect(result.code, result.stderr).toBe(0)
    expect(result.routes).toEqual([`GET ${addon}`, `GET ${detail}`, `POST ${upload}`, `GET ${upload}${uuid}/`, `POST ${versions}`])
    expect(result.stdout).toContain("unreviewed")
  })

  for (const status of ["public", "awaiting-review", "unreviewed", "incomplete", "nominated"]) {
    test(`rerun: ${status} succeeds without another submission`, async () => {
      const result = await submit({ existing: true, status })
      expect(result.code, result.stderr).toBe(0)
      expect(result.routes).toEqual([`GET ${addon}`, `GET ${detail}`])
      expect(result.stdout).toContain(status)
    })
  }

  test("rerun after interrupted source PATCH repairs only the missing source", async () => {
    const result = await submit({ existing: true, missingSource: true })
    expect(result.code, result.stderr).toBe(0)
    expect(result.routes).toEqual([`GET ${addon}`, `GET ${detail}`, `PATCH ${detail}`])
  })

  test("a disabled version fails without uploading", async () => {
    const result = await submit({ existing: true, status: "disabled" })
    expect(result.code).not.toBe(0)
    expect(result.stderr).toContain("disabled")
    expect(result.routes).toEqual([`GET ${addon}`, `GET ${detail}`])
  })

  test("validation errors stop creation; missing listing fields identify the dashboard fix", async () => {
    const invalid = await submit({ invalid: true })
    expect(invalid.code).not.toBe(0)
    expect(invalid.stderr).toContain("bad manifest")
    expect(invalid.routes.at(-1)).toBe(`GET ${upload}${uuid}/`)
    const missing = await submit({ first: true, rejectMetadata: true })
    expect(missing.code).not.toBe(0)
    expect(missing.stderr).toContain("Developer Hub")
    expect(missing.stderr).toContain("categories")
  })

  test("check validates both zips offline, even if credentials are present", async () => {
    for (const credentials of [secret, ""]) {
      const result = await submit({ env: { BROWSE_DRY_RUN: "true", AMO_JWT_SECRET: credentials } })
      expect(result.code, result.stderr).toBe(0)
      expect(result.stdout).toContain(source)
      expect(result.routes).toEqual([])
      expect(result.attested).toEqual([])
    }
    const dir = fixture()
    fs.unlinkSync(path.join(dir, source))
    expect((await submit({ env: { BROWSE_DRY_RUN: "true" } }, dir)).code).not.toBe(0)
  })

  test("missing attestations, wrong versions or IDs, corrupt archives and unsafe overrides fail before AMO", async () => {
    for (const env of [{ FAIL_FILE: zip }, { FAIL_FILE: source }, { AMO_API_BASE: "https://example.invalid" }, { AMO_CHANNEL: "invalid" }]) {
      const result = await submit({ env })
      expect(result.code).not.toBe(0)
      expect(result.routes).toEqual([])
    }
    for (const file of [zip, source]) {
      const dir = fixture()
      const manifest = JSON.stringify({ version: file === zip ? version : "0.4.0", browser_specific_settings: { gecko: { id: file === zip ? "wrong" : id } } })
      fs.writeFileSync(path.join(dir, file), archive({ [file === zip ? "manifest.json" : "firefox-ext/manifest.json"]: manifest, "BUILD.md": "build" }))
      const result = await submit({}, dir)
      expect(result.code).not.toBe(0)
      expect(result.routes).toEqual([])
      fs.writeFileSync(path.join(dir, file), "corrupt")
      expect((await submit({}, dir)).code).not.toBe(0)
    }
  })
})

test("release service includes the temporary Firefox zip only on dev", async () => {
  const dir = fixture()
  const targets = "linux-x64 linux-x64-baseline linux-arm64 linux-x64-musl linux-x64-baseline-musl linux-arm64-musl darwin-arm64 darwin-x64 darwin-x64-baseline windows-x64 windows-x64-baseline"
  for (const channel of ["latest", "dev"]) {
    const v = channel === "dev" ? `${version}-dev.1` : version
    for (const target of targets.split(" ")) fs.writeFileSync(path.join(dir, `opencode-browse-${target}-${v}.tgz`), "binary")
    fs.writeFileSync(path.join(dir, `browse-extension-${v}.zip`), "chromium")
    if (channel === "dev") fs.writeFileSync(path.join(dir, `browse-firefox-${v}.zip`), "firefox")
    const result = Bun.spawnSync(["bash", ".github/release/publish-release-service.sh", dir, dir], {
      cwd: path.resolve(import.meta.dir, ".."),
      env: { PATH: process.env.PATH, NOTES_URL: "https://example.invalid", BROWSE_CHANNEL: channel, BROWSE_VERSION: v, BROWSE_DRY_RUN: "true" },
    })
    expect(result.exitCode, result.stderr.toString()).toBe(0)
    expect(result.stdout.toString().includes(`firefox browse-firefox-${v}.zip`)).toBe(channel === "dev")
    expect(result.stdout.toString()).toContain(`chromium browse-extension-${v}.zip`)
  }
})
