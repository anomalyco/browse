import { afterAll, describe, expect, test } from "bun:test"
import { createHash, createHmac } from "node:crypto"
import { spawnSync } from "node:child_process"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import zlib from "node:zlib"

// publish-amo.sh against its own loopback fake (AMO_API_BASE): JWT verification, required attested source archive,
// unlisted signing + .xpi payload verification + SHA256SUMS, listed submission, idempotency, validation failures,
// dry-run, and guardrails.

const repoRoot = path.resolve(import.meta.dir, "..")
const script = path.join(repoRoot, ".github", "release", "publish-amo.sh")
const releaseServiceScript = path.join(repoRoot, ".github", "release", "publish-release-service.sh")
const addonId = "browse@example.invalid"
const encodedAddon = encodeURIComponent(addonId)
const issuer = "user:123456:789"
const secret = "test-amo-jwt-secret-value"

const tempDirs: string[] = []
afterAll(() => {
  for (const dir of tempDirs) fs.rmSync(dir, { recursive: true, force: true })
})

function b64urlDecode(segment: string): Buffer {
  const padded = segment + "=".repeat((4 - (segment.length % 4)) % 4)
  return Buffer.from(padded.replace(/-/g, "+").replace(/_/g, "/"), "base64")
}

function b64urlEncode(buf: Buffer): string {
  return buf.toString("base64").replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "")
}

function verifyJwt(authHeader: string | null) {
  expect(authHeader).toBeTruthy()
  expect(authHeader!.startsWith("JWT ")).toBe(true)
  const token = authHeader!.slice(4)
  const parts = token.split(".")
  expect(parts).toHaveLength(3)
  const [headerSeg, payloadSeg, sigSeg] = parts as [string, string, string]
  const header = JSON.parse(b64urlDecode(headerSeg).toString("utf8")) as Record<string, unknown>
  const payload = JSON.parse(b64urlDecode(payloadSeg).toString("utf8")) as Record<string, unknown>
  expect(header).toEqual({ alg: "HS256", typ: "JWT" })
  expect(payload.iss).toBe(issuer)
  expect(typeof payload.jti).toBe("string")
  expect((payload.jti as string).length).toBeGreaterThanOrEqual(16)
  expect(typeof payload.iat).toBe("number")
  expect(typeof payload.exp).toBe("number")
  const lifetime = (payload.exp as number) - (payload.iat as number)
  expect(lifetime).toBeGreaterThan(0)
  expect(lifetime).toBeLessThanOrEqual(300)
  const expectedSig = b64urlEncode(createHmac("sha256", secret).update(`${headerSeg}.${payloadSeg}`).digest())
  expect(sigSeg).toBe(expectedSig)
  return { token, jti: payload.jti as string }
}

type ZipEntrySpec = {
  name: string
  data: string | Buffer
  mode?: number
}

// Minimal uncompressed ZIP writer supporting regular files, directories, symlinks, and arbitrary entry names.
function writeZip(zipPath: string, entries: ZipEntrySpec[]) {
  const localParts: Buffer[] = []
  const centralParts: Buffer[] = []
  let offset = 0
  for (const entry of entries) {
    const nameBuf = Buffer.from(entry.name, "utf8")
    const dataBuf = Buffer.isBuffer(entry.data) ? entry.data : Buffer.from(entry.data, "utf8")
    const crc = zlib.crc32(dataBuf) >>> 0
    const isDir = entry.name.endsWith("/")
    const unixMode = entry.mode ?? (isDir ? 0o040755 : 0o100644)

    const local = Buffer.alloc(30 + nameBuf.length)
    local.writeUInt32LE(0x04034b50, 0)
    local.writeUInt16LE(20, 4)
    local.writeUInt16LE(0, 6)
    local.writeUInt16LE(0, 8)
    local.writeUInt32LE(crc, 14)
    local.writeUInt32LE(dataBuf.length, 18)
    local.writeUInt32LE(dataBuf.length, 22)
    local.writeUInt16LE(nameBuf.length, 26)
    nameBuf.copy(local, 30)
    localParts.push(local, dataBuf)

    const central = Buffer.alloc(46 + nameBuf.length)
    central.writeUInt32LE(0x02014b50, 0)
    central.writeUInt16LE((3 << 8) | 20, 4) // Unix creator, version 2.0
    central.writeUInt16LE(20, 6)
    central.writeUInt32LE(crc, 16)
    central.writeUInt32LE(dataBuf.length, 20)
    central.writeUInt32LE(dataBuf.length, 24)
    central.writeUInt16LE(nameBuf.length, 28)
    central.writeUInt32LE((unixMode << 16) >>> 0, 38)
    central.writeUInt32LE(offset, 42)
    nameBuf.copy(central, 46)
    centralParts.push(central)

    offset += local.length + dataBuf.length
  }
  const centralSize = centralParts.reduce((sum, buf) => sum + buf.length, 0)
  const eocd = Buffer.alloc(22)
  eocd.writeUInt32LE(0x06054b50, 0)
  eocd.writeUInt16LE(entries.length, 8)
  eocd.writeUInt16LE(entries.length, 10)
  eocd.writeUInt32LE(centralSize, 12)
  eocd.writeUInt32LE(offset, 16)
  fs.writeFileSync(zipPath, Buffer.concat([...localParts, ...centralParts, eocd]))
  return zipPath
}

const mozillaMetaInfEntries: ZipEntrySpec[] = [
  { name: "META-INF/", data: "", mode: 0o040755 },
  { name: "META-INF/manifest.mf", data: "Manifest-Version: 1.0\n" },
  { name: "META-INF/mozilla.sf", data: "Signature-Version: 1.0\n" },
  { name: "META-INF/mozilla.rsa", data: Buffer.from([0x30, 0x82, 0x01, 0x02]) },
  { name: "META-INF/cose.manifest", data: "Manifest-Version: 1.0\n" },
  { name: "META-INF/cose.sig", data: Buffer.from([0xd2, 0x84, 0x43, 0xa1]) },
]

function defaultPayloadEntries(manifest: Record<string, unknown>): ZipEntrySpec[] {
  return [
    { name: "manifest.json", data: JSON.stringify(manifest) },
    { name: "background.js", data: "console.log('browse firefox background');\n" },
    { name: "sub/helper.js", data: "export const ok = true;\n" },
  ]
}

function workspace(options: {
  manifestVersion?: string
  geckoId?: string | null
  sourceArchive?: "valid" | "missing" | "empty" | "corrupt"
  failAttestationFor?: string
  extraPayloadEntries?: ZipEntrySpec[]
  signedXpiEntries?: (payload: ZipEntrySpec[]) => ZipEntrySpec[]
} = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-publish-amo-"))
  tempDirs.push(dir)
  const build = path.join(dir, "build")
  const out = path.join(dir, "out")
  fs.mkdirSync(build)

  const manifest: Record<string, unknown> = {
    manifest_version: 3,
    name: "OpenCode Browse",
    version: options.manifestVersion ?? "0.1.1",
  }
  if (options.geckoId !== null) {
    manifest.browser_specific_settings = { gecko: { id: options.geckoId ?? addonId } }
  }
  const payload = [...defaultPayloadEntries(manifest), ...(options.extraPayloadEntries ?? [])]
  writeZip(path.join(build, "browse-firefox-0.1.1.zip"), payload)

  const sourceMode = options.sourceArchive ?? "valid"
  const sourcePath = path.join(build, "browse-firefox-source-0.1.1.zip")
  if (sourceMode === "valid") {
    writeZip(sourcePath, [{ name: "README.md", data: "source archive\n" }])
  } else if (sourceMode === "empty") {
    fs.writeFileSync(sourcePath, "")
  } else if (sourceMode === "corrupt") {
    fs.writeFileSync(sourcePath, "not-a-zip")
  }

  const xpiEntries = options.signedXpiEntries
    ? options.signedXpiEntries(payload)
    : [...payload, ...mozillaMetaInfEntries]
  const signedXpiPath = writeZip(path.join(dir, "signed.xpi"), xpiEntries)
  const signedXpiBytes = fs.readFileSync(signedXpiPath)

  const attestationLog = path.join(dir, "attestations.log")
  const bin = path.join(dir, "bin")
  fs.mkdirSync(bin)
  const failTarget = options.failAttestationFor ?? ""
  fs.writeFileSync(
    path.join(bin, "gh"),
    [
      "#!/usr/bin/env bash",
      'case "$1 $2" in',
      '  "attestation verify")',
      `    printf '%s\\n' "$(basename "$3")" >> "${attestationLog}"`,
      failTarget ? `    [ "$(basename "$3")" = "${failTarget}" ] && exit 1` : "    true",
      "    exit 0",
      "    ;;",
      "  *) exit 1 ;;",
      "esac",
      "",
    ].join("\n"),
    { mode: 0o755 },
  )
  return { dir, build, out, bin, signedXpiBytes, attestationLog }
}

type Scenario = {
  existing?: { status: number; body: unknown }
  uploadPolls?: Array<Record<string, unknown>>
  createVersion?: { status?: number; body: unknown }
  signPolls?: Array<Record<string, unknown>>
  env?: Record<string, string>
  workspace?: Parameters<typeof workspace>[0]
  omitOutDir?: boolean
  existingSignedDownload?: boolean
}

async function run(scenario: Scenario = {}) {
  const ws = workspace(scenario.workspace)
  const requests: string[] = []
  const jtis: string[] = []
  const tokens: string[] = []
  const state = {
    uploadChannel: null as string | null,
    versionCreateContentType: "",
    versionCreateHasSource: false,
    versionCreateUploadUuid: null as string | null,
    uploadPollIndex: 0,
    signPollIndex: 0,
  }

  const server = Bun.serve({
    hostname: "127.0.0.1",
    port: 0,
    async fetch(request): Promise<Response> {
      const url = new URL(request.url)
      requests.push(`${request.method} ${url.pathname}`)
      const { token, jti } = verifyJwt(request.headers.get("authorization"))
      tokens.push(token)
      jtis.push(jti)

      if (request.method === "GET" && url.pathname === `/api/v5/addons/addon/${encodedAddon}/versions/0.1.1/`) {
        if (scenario.existingSignedDownload) {
          return Response.json({
            id: 42,
            version: "0.1.1",
            channel: "unlisted",
            file: { status: "public", url: `${url.origin}/downloads/browse-firefox-0.1.1.xpi` },
          })
        }
        if (scenario.existing) {
          return Response.json(scenario.existing.body, { status: scenario.existing.status })
        }
        return Response.json({ detail: "Not found." }, { status: 404 })
      }

      if (request.method === "POST" && url.pathname === "/api/v5/addons/upload/") {
        const form = await request.formData()
        state.uploadChannel = String(form.get("channel") ?? "")
        expect(form.get("upload")).toBeTruthy()
        return Response.json(
          { uuid: "up-123", channel: state.uploadChannel, processed: false, valid: false },
          { status: 201 },
        )
      }

      if (request.method === "GET" && url.pathname === "/api/v5/addons/upload/up-123/") {
        const polls = scenario.uploadPolls ?? [
          { uuid: "up-123", processed: false, valid: false },
          { uuid: "up-123", processed: true, valid: true, version: "0.1.1" },
        ]
        const body = polls[Math.min(state.uploadPollIndex++, polls.length - 1)]!
        return Response.json(body)
      }

      if (request.method === "POST" && url.pathname === `/api/v5/addons/addon/${encodedAddon}/versions/`) {
        state.versionCreateContentType = request.headers.get("content-type") ?? ""
        if (state.versionCreateContentType.includes("multipart/form-data")) {
          const form = await request.formData()
          state.versionCreateUploadUuid = String(form.get("upload") ?? "")
          state.versionCreateHasSource = form.get("source") !== null
        } else {
          const json = (await request.json()) as { upload?: string }
          state.versionCreateUploadUuid = json.upload ?? null
        }
        const body = scenario.createVersion?.body ?? {
          id: 42,
          version: "0.1.1",
          channel: state.uploadChannel ?? "unlisted",
          file: { status: "unreviewed", url: "" },
        }
        return Response.json(body, { status: scenario.createVersion?.status ?? 201 })
      }

      if (request.method === "GET" && url.pathname === `/api/v5/addons/addon/${encodedAddon}/versions/42/`) {
        const defaultDownloadUrl = `${url.origin}/downloads/browse-firefox-0.1.1.xpi`
        const polls = scenario.signPolls ?? [
          { id: 42, version: "0.1.1", channel: "unlisted", file: { status: "unreviewed", url: "" } },
          { id: 42, version: "0.1.1", channel: "unlisted", file: { status: "public", url: defaultDownloadUrl } },
        ]
        const body = polls[Math.min(state.signPollIndex++, polls.length - 1)]!
        return Response.json(body)
      }

      if (request.method === "GET" && url.pathname === "/downloads/browse-firefox-0.1.1.xpi") {
        return new Response(ws.signedXpiBytes, { headers: { "content-type": "application/x-xpinstall" } })
      }

      return Response.json({ detail: `unhandled ${request.method} ${url.pathname}` }, { status: 404 })
    },
  })

  const env: Record<string, string | undefined> = {
    ...process.env,
    PATH: `${ws.bin}:${process.env.PATH ?? ""}`,
    NO_PROXY: "127.0.0.1,localhost",
    no_proxy: "127.0.0.1,localhost",
    AMO_API_BASE: `http://127.0.0.1:${server.port}`,
    AMO_JWT_ISSUER: issuer,
    AMO_JWT_SECRET: secret,
    AMO_ADDON_ID: addonId,
    AMO_CHANNEL: "unlisted",
    AMO_POLL_SECONDS: "0",
    GITHUB_REPOSITORY: "anomalyco/browse",
    GITHUB_ACTIONS: "",
    GITHUB_STEP_SUMMARY: "",
    BROWSE_VERSION: "0.1.1",
    BROWSE_DRY_RUN: "false",
    ...scenario.env,
  }
  const args = scenario.omitOutDir ? [script, ws.build] : [script, ws.build, ws.out]

  try {
    const proc = Bun.spawn(["bash", ...args], { cwd: repoRoot, env, stdout: "pipe", stderr: "pipe" })
    const [stdout, stderr, code] = await Promise.all([
      new Response(proc.stdout).text(),
      new Response(proc.stderr).text(),
      proc.exited,
    ])
    const attested = fs.existsSync(ws.attestationLog)
      ? fs.readFileSync(ws.attestationLog, "utf8").trim().split("\n").filter(Boolean)
      : []
    return {
      code,
      stdout,
      stderr,
      requests,
      jtis,
      tokens,
      attested,
      out: ws.out,
      signedXpiBytes: ws.signedXpiBytes,
      uploadChannel: state.uploadChannel,
      versionCreateContentType: state.versionCreateContentType,
      versionCreateHasSource: state.versionCreateHasSource,
      versionCreateUploadUuid: state.versionCreateUploadUuid,
      port: server.port,
    }
  } finally {
    server.stop(true)
  }
}

describe("publish-amo.sh", () => {
  test("signs unlisted build end-to-end with required source archive, validates JWTs, downloads .xpi, and writes SHA256SUMS", async () => {
    const result = await run({ env: { GITHUB_ACTIONS: "true" } })
    expect(result.code, result.stderr).toBe(0)
    expect(result.uploadChannel).toBe("unlisted")
    expect(result.versionCreateContentType).toContain("multipart/form-data")
    expect(result.versionCreateUploadUuid).toBe("up-123")
    expect(result.versionCreateHasSource).toBe(true)
    expect(result.attested).toEqual(["browse-firefox-0.1.1.zip", "browse-firefox-source-0.1.1.zip"])
    expect(result.requests).toEqual([
      `GET /api/v5/addons/addon/${encodedAddon}/versions/0.1.1/`,
      "POST /api/v5/addons/upload/",
      "GET /api/v5/addons/upload/up-123/",
      "GET /api/v5/addons/upload/up-123/",
      `POST /api/v5/addons/addon/${encodedAddon}/versions/`,
      `GET /api/v5/addons/addon/${encodedAddon}/versions/42/`,
      `GET /api/v5/addons/addon/${encodedAddon}/versions/42/`,
      "GET /downloads/browse-firefox-0.1.1.xpi",
    ])
    // Every request minted a fresh JWT with a unique jti and masked it in GitHub Actions.
    expect(new Set(result.jtis).size).toBe(result.requests.length)
    for (const token of result.tokens) {
      expect(result.stdout).toContain(`::add-mask::${token}`)
    }
    expect(result.stdout).not.toContain(secret)
    expect(result.stderr).not.toContain(secret)

    const xpiPath = path.join(result.out, "browse-firefox-0.1.1.xpi")
    expect(fs.existsSync(xpiPath)).toBe(true)
    const downloaded = fs.readFileSync(xpiPath)
    expect(downloaded.equals(result.signedXpiBytes)).toBe(true)
    const expectedHash = createHash("sha256").update(downloaded).digest("hex")
    const sums = fs.readFileSync(path.join(result.out, "SHA256SUMS"), "utf8").trim()
    expect(sums).toBe(`${expectedHash}  browse-firefox-0.1.1.xpi`)
  })

  test("submits listed build with required source archive without waiting for approval", async () => {
    const result = await run({
      env: { AMO_CHANNEL: "listed" },
      createVersion: {
        body: { id: 42, version: "0.1.1", channel: "listed", file: { status: "unreviewed", url: "" } },
      },
    })
    expect(result.code, result.stderr).toBe(0)
    expect(result.uploadChannel).toBe("listed")
    expect(result.versionCreateContentType).toContain("multipart/form-data")
    expect(result.versionCreateHasSource).toBe(true)
    expect(result.versionCreateUploadUuid).toBe("up-123")
    expect(result.attested).toEqual(["browse-firefox-0.1.1.zip", "browse-firefox-source-0.1.1.zip"])
    expect(result.stdout).toContain("Submitted 0.1.1")
    expect(result.stdout).toContain("channel: listed, status: unreviewed")
    expect(fs.existsSync(path.join(result.out, "browse-firefox-0.1.1.xpi"))).toBe(false)
    expect(result.requests).toEqual([
      `GET /api/v5/addons/addon/${encodedAddon}/versions/0.1.1/`,
      "POST /api/v5/addons/upload/",
      "GET /api/v5/addons/upload/up-123/",
      "GET /api/v5/addons/upload/up-123/",
      `POST /api/v5/addons/addon/${encodedAddon}/versions/`,
    ])
  })

  test("fails cleanly when source archive is missing, empty, corrupt, or unattested (normal and dry-run)", async () => {
    const missingNormal = await run({ workspace: { sourceArchive: "missing" } })
    expect(missingNormal.code).toBe(1)
    expect(missingNormal.stderr).toContain("Missing")
    expect(missingNormal.stderr).toContain("browse-firefox-source-0.1.1.zip")
    expect(missingNormal.requests).toEqual([])

    const missingDryRunNoCreds = await run({
      workspace: { sourceArchive: "missing" },
      env: { BROWSE_DRY_RUN: "true", AMO_JWT_ISSUER: "", AMO_JWT_SECRET: "" },
    })
    expect(missingDryRunNoCreds.code).toBe(1)
    expect(missingDryRunNoCreds.stderr).toContain("Missing")
    expect(missingDryRunNoCreds.stderr).toContain("browse-firefox-source-0.1.1.zip")
    expect(missingDryRunNoCreds.requests).toEqual([])

    const missingDryRunWithCreds = await run({
      workspace: { sourceArchive: "missing" },
      env: { BROWSE_DRY_RUN: "true" },
    })
    expect(missingDryRunWithCreds.code).toBe(1)
    expect(missingDryRunWithCreds.stderr).toContain("browse-firefox-source-0.1.1.zip")
    expect(missingDryRunWithCreds.requests).toEqual([])

    const emptySource = await run({ workspace: { sourceArchive: "empty" }, env: { BROWSE_DRY_RUN: "true" } })
    expect(emptySource.code).toBe(1)
    expect(emptySource.stderr).toContain("Empty source archive")
    expect(emptySource.requests).toEqual([])

    const corruptSource = await run({ workspace: { sourceArchive: "corrupt" }, env: { BROWSE_DRY_RUN: "true" } })
    expect(corruptSource.code).toBe(1)
    expect(corruptSource.stderr).toContain("Invalid source archive")
    expect(corruptSource.requests).toEqual([])

    const unattestedSource = await run({ workspace: { failAttestationFor: "browse-firefox-source-0.1.1.zip" } })
    expect(unattestedSource.code).toBe(1)
    expect(unattestedSource.stderr).toContain("No attestation")
    expect(unattestedSource.stderr).toContain("browse-firefox-source-0.1.1.zip")
    expect(unattestedSource.requests).toEqual([])
  })

  test("is idempotent on rerun when already-signed XPI matches attested payload + META-INF signing files", async () => {
    const result = await run({ existingSignedDownload: true })
    expect(result.code, result.stderr).toBe(0)
    expect(result.stdout).toContain("already on AMO")
    expect(result.requests).toEqual([
      `GET /api/v5/addons/addon/${encodedAddon}/versions/0.1.1/`,
      "GET /downloads/browse-firefox-0.1.1.xpi",
    ])
    expect(fs.existsSync(path.join(result.out, "browse-firefox-0.1.1.xpi"))).toBe(true)
    expect(fs.existsSync(path.join(result.out, "SHA256SUMS"))).toBe(true)
  })

  test("fails hard on rerun when already-signed XPI has modified, missing, extra, symlink, or traversal entries", async () => {
    const cases: Array<{ label: string; expectedErr: string; builder: (payload: ZipEntrySpec[]) => ZipEntrySpec[] }> = [
      {
        label: "modified payload file",
        expectedErr: "payload differs from attested build ZIP",
        builder: (payload) => [
          ...payload.map((e) => (e.name === "background.js" ? { ...e, data: "console.log('tampered');\n" } : e)),
          ...mozillaMetaInfEntries,
        ],
      },
      {
        label: "missing payload file",
        expectedErr: "missing payload file(s)",
        builder: (payload) => [...payload.filter((e) => e.name !== "sub/helper.js"), ...mozillaMetaInfEntries],
      },
      {
        label: "extra file outside META-INF",
        expectedErr: "unexpected extra file",
        builder: (payload) => [
          ...payload,
          ...mozillaMetaInfEntries,
          { name: "injected.js", data: "alert(1)\n" },
        ],
      },
      {
        label: "undocumented extra file inside META-INF",
        expectedErr: "unexpected extra file",
        builder: (payload) => [
          ...payload,
          ...mozillaMetaInfEntries,
          { name: "META-INF/evil.js", data: "alert(1)\n" },
        ],
      },
      {
        label: "symlink entry",
        expectedErr: "disallowed entry type",
        builder: (payload) => [
          ...payload,
          ...mozillaMetaInfEntries,
          { name: "link.js", data: "manifest.json", mode: 0o120777 },
        ],
      },
      {
        label: "path traversal entry",
        expectedErr: "unsafe entry path",
        builder: (payload) => [
          ...payload,
          ...mozillaMetaInfEntries,
          { name: "../escape.js", data: "nope\n" },
        ],
      },
      {
        label: "duplicate entry shadowing",
        expectedErr: "duplicate entry",
        builder: (payload) => [
          ...payload,
          { name: "background.js", data: "console.log('shadow');\n" },
          ...mozillaMetaInfEntries,
        ],
      },
      {
        label: "VMS ;digits version suffix masquerading as required payload file",
        expectedErr: "missing payload file(s)",
        builder: (payload) => [
          ...payload.map((e) => (e.name === "background.js" ? { ...e, name: "background.js;1" } : e)),
          ...mozillaMetaInfEntries,
        ],
      },
      {
        label: "unsigned archive missing META-INF signature",
        expectedErr: "missing Mozilla signing metadata",
        builder: (payload) => [...payload],
      },
    ]

    for (const c of cases) {
      const result = await run({
        existingSignedDownload: true,
        workspace: { signedXpiEntries: c.builder },
      })
      expect(result.code, `${c.label}: expected failure, got stdout=${result.stdout}`).toBe(1)
      expect(result.stderr, `${c.label}: stderr=${result.stderr}`).toContain(c.expectedErr)
      expect(fs.existsSync(path.join(result.out, "browse-firefox-0.1.1.xpi")), `${c.label}: no xpi written`).toBe(false)
      expect(fs.existsSync(path.join(result.out, "SHA256SUMS")), `${c.label}: no SHA256SUMS written`).toBe(false)
    }
  })

  test("verifies payload entry named '-' and subsequent entries without sha256sum consuming stdin", async () => {
    const dashEntry: ZipEntrySpec = { name: "-", data: "dash-payload\n" }

    const ok = await run({
      existingSignedDownload: true,
      workspace: { extraPayloadEntries: [dashEntry] },
    })
    expect(ok.code, ok.stderr).toBe(0)

    const tamperedAfterDash = await run({
      existingSignedDownload: true,
      workspace: {
        extraPayloadEntries: [dashEntry],
        signedXpiEntries: (payload) => [
          ...payload.map((e) => (e.name === "background.js" ? { ...e, data: "console.log('tampered');\n" } : e)),
          ...mozillaMetaInfEntries,
        ],
      },
    })
    expect(tamperedAfterDash.code).toBe(1)
    expect(tamperedAfterDash.stderr).toContain("payload differs from attested build ZIP")
    expect(tamperedAfterDash.stderr).toContain("background.js")

    const tamperedDash = await run({
      existingSignedDownload: true,
      workspace: {
        extraPayloadEntries: [dashEntry],
        signedXpiEntries: (payload) => [
          ...payload.map((e) => (e.name === "-" ? { ...e, data: "tampered-dash\n" } : e)),
          ...mozillaMetaInfEntries,
        ],
      },
    })
    expect(tamperedDash.code).toBe(1)
    expect(tamperedDash.stderr).toContain("payload differs from attested build ZIP")
    expect(tamperedDash.stderr).toContain("modified: -")
  })

  test("is idempotent when listed version is already awaiting review", async () => {
    const result = await run({
      env: { AMO_CHANNEL: "listed" },
      existing: {
        status: 200,
        body: { id: 42, version: "0.1.1", channel: "listed", file: { status: "unreviewed", url: "" } },
      },
    })
    expect(result.code, result.stderr).toBe(0)
    expect(result.stdout).toContain("already submitted on AMO")
    expect(result.requests).toEqual([`GET /api/v5/addons/addon/${encodedAddon}/versions/0.1.1/`])
  })

  test("fails without re-uploading when existing version is disabled or rejected", async () => {
    const result = await run({
      existing: {
        status: 200,
        body: { id: 42, version: "0.1.1", channel: "unlisted", file: { status: "disabled", url: "" } },
      },
    })
    expect(result.code).toBe(1)
    expect(result.stderr).toContain("disabled or rejected")
    expect(result.requests).toEqual([`GET /api/v5/addons/addon/${encodedAddon}/versions/0.1.1/`])
  })

  test("surfaces AMO validation errors clearly and stops before creating a version", async () => {
    const result = await run({
      uploadPolls: [
        {
          uuid: "up-123",
          processed: true,
          valid: false,
          validation: {
            messages: [
              {
                id: ["MANIFEST_FIELD_INVALID"],
                type: "error",
                message: "background.service_worker is unsupported",
                description: "Use background.scripts instead",
              },
            ],
          },
        },
      ],
    })
    expect(result.code).toBe(1)
    expect(result.stderr).toContain("MANIFEST_FIELD_INVALID")
    expect(result.stderr).toContain("background.service_worker is unsupported")
    expect(result.requests).not.toContain(`POST /api/v5/addons/addon/${encodedAddon}/versions/`)
  })

  test("dry-run without credentials checks zip/source/manifest and makes zero requests", async () => {
    const result = await run({
      env: {
        BROWSE_DRY_RUN: "true",
        AMO_JWT_ISSUER: "",
        AMO_JWT_SECRET: "",
      },
    })
    expect(result.code, result.stderr).toBe(0)
    expect(result.stdout).toContain("Mozilla Add-ons (dry run)")
    expect(result.stdout).toContain("Would include source archive browse-firefox-source-0.1.1.zip.")
    expect(result.requests).toEqual([])
  })

  test("dry-run with credentials checks status only and uploads nothing", async () => {
    const result = await run({ env: { BROWSE_DRY_RUN: "true" } })
    expect(result.code, result.stderr).toBe(0)
    expect(result.stdout).toContain("Mozilla Add-ons (dry run)")
    expect(result.stdout).toContain("Would include source archive browse-firefox-source-0.1.1.zip.")
    expect(result.requests).toEqual([`GET /api/v5/addons/addon/${encodedAddon}/versions/0.1.1/`])
  })

  test("rejects non-loopback AMO_API_BASE before making any requests", async () => {
    const result = await run({ env: { AMO_API_BASE: "https://evil.example.invalid" } })
    expect(result.code).toBe(1)
    expect(result.stderr).toContain("loopback")
    expect(result.requests).toEqual([])
  })

  test("rejects mismatched manifest version and mismatched addon ID before making any requests", async () => {
    const badVersion = await run({ workspace: { manifestVersion: "0.1.0" } })
    expect(badVersion.code).toBe(1)
    expect(badVersion.stderr).toContain("manifest version 0.1.0, not 0.1.1")
    expect(badVersion.requests).toEqual([])

    const badId = await run({ workspace: { geckoId: "wrong@example.invalid" } })
    expect(badId.code).toBe(1)
    expect(badId.stderr).toContain("wrong@example.invalid")
    expect(badId.requests).toEqual([])

    const missingId = await run({ workspace: { geckoId: null } })
    expect(missingId.code).toBe(1)
    expect(missingId.stderr).toContain("browser_specific_settings.gecko.id")
    expect(missingId.requests).toEqual([])
  })

  test("publish-release-service.sh dry-run includes optional firefox target only when 5th arg is passed", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-release-svc-"))
    tempDirs.push(dir)
    const build = path.join(dir, "build")
    const binaries = path.join(dir, "binaries")
    const firefoxSigned = path.join(dir, "firefox-signed")
    fs.mkdirSync(build)
    fs.mkdirSync(binaries)
    fs.mkdirSync(firefoxSigned)
    fs.writeFileSync(path.join(build, "browse-extension-0.1.1.zip"), "zip")
    fs.writeFileSync(path.join(firefoxSigned, "browse-firefox-0.1.1.xpi"), "xpi")
    const targets = [
      "linux-x64",
      "linux-x64-baseline",
      "linux-arm64",
      "linux-x64-musl",
      "linux-x64-baseline-musl",
      "linux-arm64-musl",
      "darwin-arm64",
      "darwin-x64",
      "darwin-x64-baseline",
      "windows-x64",
      "windows-x64-baseline",
    ]
    for (const target of targets) {
      fs.writeFileSync(path.join(binaries, `opencode-browse-${target}-0.1.1.tgz`), "tgz")
    }
    const baseEnv = {
      ...process.env,
      BROWSE_VERSION: "0.1.1",
      BROWSE_CHANNEL: "latest",
      BROWSE_DRY_RUN: "true",
      NOTES_URL: "https://github.com/anomalyco/browse/commit/abc",
      GITHUB_STEP_SUMMARY: "",
    }
    const withoutFirefox = spawnSync("bash", [releaseServiceScript, build, binaries], {
      cwd: repoRoot,
      env: baseEnv,
      encoding: "utf8",
    })
    expect(withoutFirefox.status, withoutFirefox.stderr).toBe(0)
    expect(withoutFirefox.stdout).toContain("- extension stable chromium browse-extension-0.1.1.zip")
    expect(withoutFirefox.stdout).not.toContain("firefox")

    const withFirefox = spawnSync("bash", [releaseServiceScript, build, binaries, "", "", firefoxSigned], {
      cwd: repoRoot,
      env: baseEnv,
      encoding: "utf8",
    })
    expect(withFirefox.status, withFirefox.stderr).toBe(0)
    expect(withFirefox.stdout).toContain("- extension stable chromium browse-extension-0.1.1.zip")
    expect(withFirefox.stdout).toContain("- extension stable firefox browse-firefox-0.1.1.xpi")

    const emptyFirefoxDir = path.join(dir, "firefox-missing")
    fs.mkdirSync(emptyFirefoxDir)
    const missingFirefox = spawnSync("bash", [releaseServiceScript, build, binaries, "", "", emptyFirefoxDir], {
      cwd: repoRoot,
      env: baseEnv,
      encoding: "utf8",
    })
    expect(missingFirefox.status).toBe(1)
    expect(missingFirefox.stderr).toContain("Missing")
    expect(missingFirefox.stderr).toContain("browse-firefox-0.1.1.xpi")
  })
})