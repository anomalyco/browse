import { afterAll, describe, expect, test } from "bun:test"
import { createHash } from "node:crypto"
import { spawnSync } from "node:child_process"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"

// push-aur.sh against local tarballs and a local bare git repo (AUR_REPO_URL): verifies SHA256SUMS + attestation,
// PKGBUILD/.SRCINFO generation and parity, idempotent reruns, and security guardrails. Nothing leaves the machine.

const repoRoot = path.resolve(import.meta.dir, "..")
const script = path.join(repoRoot, ".github", "release", "push-aur.sh")
const withSecretsScript = path.join(repoRoot, ".github", "release", "with-secrets.sh")

const tempDirs: string[] = []
afterAll(() => {
  for (const dir of tempDirs) fs.rmSync(dir, { recursive: true, force: true })
})

function sha256(file: string) {
  return createHash("sha256").update(fs.readFileSync(file)).digest("hex")
}

function makeTarball(dest: string, target: string, version: string, payload: string) {
  const stage = fs.mkdtempSync(path.join(os.tmpdir(), "browse-aur-tar-"))
  tempDirs.push(stage)
  const pkgDir = path.join(stage, "package")
  fs.mkdirSync(path.join(pkgDir, "bin"), { recursive: true })
  fs.writeFileSync(path.join(pkgDir, "bin", "browse"), `#!/bin/sh\necho "${payload}"\n`, { mode: 0o755 })
  fs.writeFileSync(path.join(pkgDir, "LICENSE"), "MIT License\n")
  fs.writeFileSync(
    path.join(pkgDir, "package.json"),
    JSON.stringify({ name: `@opencode/browse-${target}`, version }, null, 2) + "\n",
  )
  const tar = spawnSync("tar", ["-czf", dest, "-C", stage, "package/bin/browse", "package/LICENSE", "package/package.json"], {
    encoding: "utf8",
  })
  if (tar.status !== 0) throw new Error(`tar failed: ${tar.stderr}`)
  return sha256(dest)
}

function createFixture(version = "0.4.0") {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-push-aur-"))
  tempDirs.push(dir)
  const binaries = path.join(dir, "binaries")
  fs.mkdirSync(binaries)

  const x64Name = `opencode-browse-linux-x64-${version}.tgz`
  const arm64Name = `opencode-browse-linux-arm64-${version}.tgz`
  const x64Hash = makeTarball(path.join(binaries, x64Name), "linux-x64", version, `x64-${version}`)
  const arm64Hash = makeTarball(path.join(binaries, arm64Name), "linux-arm64", version, `arm64-${version}`)

  fs.writeFileSync(path.join(binaries, "SHA256SUMS"), `${x64Hash}  ${x64Name}\n${arm64Hash}  ${arm64Name}\n`)

  const bin = path.join(dir, "bin")
  fs.mkdirSync(bin)
  const ghLog = path.join(dir, "gh.log")
  fs.writeFileSync(
    path.join(bin, "gh"),
    [
      "#!/usr/bin/env bash",
      `printf '%s\n' "$*" >> "${ghLog}"`,
      'case "$1 $2" in',
      '  "attestation verify") exit 0 ;;',
      "  *) exit 1 ;;",
      "esac",
      "",
    ].join("\n"),
    { mode: 0o755 },
  )

  return { dir, binaries, bin, ghLog, x64Hash, arm64Hash, x64Name, arm64Name }
}

function runPushAur(binaries: string, bin: string, extraEnv: Record<string, string | undefined>) {
  const env: Record<string, string | undefined> = {
    ...process.env,
    PATH: `${bin}:${process.env.PATH ?? ""}`,
    GITHUB_REPOSITORY: "anomalyco/browse",
    GITHUB_ACTIONS: "",
    GITHUB_STEP_SUMMARY: "",
    AUR_SSH_KEY: undefined,
    AUR_SSH_PRIVATE_KEY: undefined,
    AUR_REPO_URL: undefined,
    AUR_OUT_DIR: undefined,
    BROWSE_RELEASE_SERVICE: undefined,
    ...extraEnv,
  }
  for (const key of Object.keys(env)) {
    if (env[key] === undefined) delete env[key]
  }
  return spawnSync("bash", [script, binaries], {
    cwd: repoRoot,
    env: env as Record<string, string>,
    encoding: "utf8",
  })
}

describe("push-aur.sh", () => {
  test("dry-run generates and validates deterministic PKGBUILD and .SRCINFO without AUR_SSH_KEY", () => {
    const fx = createFixture("0.4.0")
    const outDir = path.join(fx.dir, "out")
    const result = runPushAur(fx.binaries, fx.bin, {
      BROWSE_VERSION: "0.4.0",
      BROWSE_DRY_RUN: "true",
      AUR_OUT_DIR: outDir,
    })
    expect(result.status, `stdout: ${result.stdout}\nstderr: ${result.stderr}`).toBe(0)
    expect(result.stdout).toContain("AUR (dry run)")
    expect(fs.existsSync(fx.ghLog)).toBe(false)

    const pkgbuild = fs.readFileSync(path.join(outDir, "PKGBUILD"), "utf8")
    const srcinfo = fs.readFileSync(path.join(outDir, ".SRCINFO"), "utf8")

    const expectedX64Url = `https://anoma.ly/release/browse/files/${fx.x64Hash}/${fx.x64Name}`
    const expectedArm64Url = `https://anoma.ly/release/browse/files/${fx.arm64Hash}/${fx.arm64Name}`

    expect(pkgbuild).toContain("pkgname=opencode-browse-bin\n")
    expect(pkgbuild).toContain("pkgver=0.4.0\n")
    expect(pkgbuild).toContain("pkgrel=1\n")
    expect(pkgbuild).toContain("arch=('x86_64' 'aarch64')\n")
    expect(pkgbuild).toContain("provides=('opencode-browse')\n")
    expect(pkgbuild).toContain("conflicts=('opencode-browse')\n")
    expect(pkgbuild).toContain(`source_x86_64=("https://anoma.ly/release/browse/files/${fx.x64Hash}/opencode-browse-linux-x64-${"$"}{pkgver}.tgz")\n`)
    expect(pkgbuild).toContain(`source_aarch64=("https://anoma.ly/release/browse/files/${fx.arm64Hash}/opencode-browse-linux-arm64-${"$"}{pkgver}.tgz")\n`)
    expect(pkgbuild).toContain(`sha256sums_x86_64=('${fx.x64Hash}')\n`)
    expect(pkgbuild).toContain(`sha256sums_aarch64=('${fx.arm64Hash}')\n`)
    expect(pkgbuild).toContain('install -Dm755 "${srcdir}/package/bin/browse" "${pkgdir}/usr/bin/browse"')
    expect(pkgbuild).toContain('install -Dm644 "${srcdir}/package/LICENSE" "${pkgdir}/usr/share/licenses/${pkgname}/LICENSE"')

    expect(srcinfo).toContain("pkgbase = opencode-browse-bin\n")
    expect(srcinfo).toContain("\tpkgver = 0.4.0\n")
    expect(srcinfo).toContain("\tarch = x86_64\n\tarch = aarch64\n")
    expect(srcinfo).toContain("\tprovides = opencode-browse\n")
    expect(srcinfo).toContain("\tconflicts = opencode-browse\n")
    expect(srcinfo).toContain(`\tsource_x86_64 = ${expectedX64Url}\n`)
    expect(srcinfo).toContain(`\tsha256sums_x86_64 = ${fx.x64Hash}\n`)
    expect(srcinfo).toContain(`\tsource_aarch64 = ${expectedArm64Url}\n`)
    expect(srcinfo).toContain(`\tsha256sums_aarch64 = ${fx.arm64Hash}\n`)
    expect(srcinfo).toContain("\npkgname = opencode-browse-bin\n")
  })

  test("pushes to a local bare git repo, is idempotent on rerun, and updates cleanly on a new version", () => {
    const fx = createFixture("0.4.0")
    const bare = path.join(fx.dir, "aur.git")
    const init = spawnSync("git", ["init", "--bare", "-q", bare], { encoding: "utf8" })
    expect(init.status, init.stderr).toBe(0)

    // First push to empty bare repo.
    const first = runPushAur(fx.binaries, fx.bin, {
      BROWSE_VERSION: "0.4.0",
      BROWSE_DRY_RUN: "false",
      AUR_REPO_URL: bare,
    })
    expect(first.status, `stdout: ${first.stdout}\nstderr: ${first.stderr}`).toBe(0)
    expect(first.stdout).toContain("AUR: https://aur.archlinux.org/packages/opencode-browse-bin (0.4.0)")

    // Both Linux tarballs were checked with gh attestation verify.
    const ghCalls = fs.readFileSync(fx.ghLog, "utf8")
    expect(ghCalls).toContain(fx.x64Name)
    expect(ghCalls).toContain(fx.arm64Name)

    const head1 = spawnSync("git", ["--git-dir", bare, "rev-parse", "refs/heads/master"], { encoding: "utf8" })
    expect(head1.status, head1.stderr).toBe(0)
    const sha1 = head1.stdout.trim()
    expect(sha1).toMatch(/^[0-9a-f]{40}$/)

    const files = spawnSync("git", ["--git-dir", bare, "ls-tree", "--name-only", "refs/heads/master"], { encoding: "utf8" })
    expect(files.stdout.trim().split("\n").sort()).toEqual([".SRCINFO", "PKGBUILD"])

    const msg1 = spawnSync("git", ["--git-dir", bare, "log", "-1", "--format=%s", "refs/heads/master"], { encoding: "utf8" })
    expect(msg1.stdout.trim()).toBe("Update to 0.4.0")

    // Idempotent rerun with unchanged version/tarballs creates no second commit.
    const second = runPushAur(fx.binaries, fx.bin, {
      BROWSE_VERSION: "0.4.0",
      BROWSE_DRY_RUN: "false",
      AUR_REPO_URL: `file://${bare}`,
    })
    expect(second.status, `stdout: ${second.stdout}\nstderr: ${second.stderr}`).toBe(0)
    expect(second.stdout).toContain("The AUR already has opencode-browse-bin 0.4.0.")
    const head2 = spawnSync("git", ["--git-dir", bare, "rev-parse", "refs/heads/master"], { encoding: "utf8" })
    expect(head2.stdout.trim()).toBe(sha1)

    // Subsequent release updates master with a second commit.
    const fx2 = createFixture("0.4.1")
    const third = runPushAur(fx2.binaries, fx2.bin, {
      BROWSE_VERSION: "0.4.1",
      BROWSE_DRY_RUN: "false",
      AUR_REPO_URL: bare,
    })
    expect(third.status, `stdout: ${third.stdout}\nstderr: ${third.stderr}`).toBe(0)
    const count = spawnSync("git", ["--git-dir", bare, "rev-list", "--count", "refs/heads/master"], { encoding: "utf8" })
    expect(count.stdout.trim()).toBe("2")
    const pkgbuild = spawnSync("git", ["--git-dir", bare, "show", "refs/heads/master:PKGBUILD"], { encoding: "utf8" }).stdout
    expect(pkgbuild).toContain("pkgver=0.4.1\n")
    expect(pkgbuild).toContain(`sha256sums_x86_64=('${fx2.x64Hash}')\n`)
    expect(pkgbuild).toContain(`sha256sums_aarch64=('${fx2.arm64Hash}')\n`)
  })

  test("rejects checksum mismatch, non-stable version, and unsafe AUR_REPO_URL overrides", () => {
    const fx = createFixture("0.4.0")

    // Non-stable version rejected.
    const dev = runPushAur(fx.binaries, fx.bin, { BROWSE_VERSION: "0.4.1-dev.5", BROWSE_DRY_RUN: "true" })
    expect(dev.status).toBe(1)
    expect(dev.stderr).toContain("Not a stable version")

    // Remote AUR_REPO_URL rejected.
    const remote = runPushAur(fx.binaries, fx.bin, {
      BROWSE_VERSION: "0.4.0",
      BROWSE_DRY_RUN: "false",
      AUR_REPO_URL: "ssh://evil.example/opencode-browse-bin.git",
    })
    expect(remote.status).toBe(1)
    expect(remote.stderr).toContain("AUR_REPO_URL must be an absolute local path or file:/// URL")

    // Combining AUR_REPO_URL with AUR_SSH_KEY rejected.
    const withKey = runPushAur(fx.binaries, fx.bin, {
      BROWSE_VERSION: "0.4.0",
      BROWSE_DRY_RUN: "false",
      AUR_REPO_URL: path.join(fx.dir, "aur.git"),
      AUR_SSH_KEY: "dummy-key",
    })
    expect(withKey.status).toBe(1)
    expect(withKey.stderr).toContain("cannot be combined with AUR_SSH_KEY")

    // Unsafe BROWSE_RELEASE_SERVICE overrides (HTTP, untrusted host, shell substitutions) are rejected.
    for (const unsafeUrl of [
      "http://anoma.ly/release",
      "https://evil.example/release",
      "https://anoma.ly/release$(id)",
      "https://anoma.ly/release`id`",
      'https://anoma.ly/release";id;#',
    ]) {
      const badRelease = runPushAur(fx.binaries, fx.bin, {
        BROWSE_VERSION: "0.4.0",
        BROWSE_DRY_RUN: "true",
        BROWSE_RELEASE_SERVICE: unsafeUrl,
      })
      expect(badRelease.status, unsafeUrl).toBe(1)
      expect(badRelease.stderr, unsafeUrl).toContain("BROWSE_RELEASE_SERVICE override is not permitted")
    }

    // Exact production HTTPS URL (with optional trailing slash) is accepted.
    const pinnedRelease = runPushAur(fx.binaries, fx.bin, {
      BROWSE_VERSION: "0.4.0",
      BROWSE_DRY_RUN: "true",
      BROWSE_RELEASE_SERVICE: "https://anoma.ly/release/",
    })
    expect(pinnedRelease.status, pinnedRelease.stderr).toBe(0)

    // Tampered SHA256SUMS rejected.
    fs.writeFileSync(
      path.join(fx.binaries, "SHA256SUMS"),
      `${"0".repeat(64)}  ${fx.x64Name}\n${fx.arm64Hash}  ${fx.arm64Name}\n`,
    )
    const tampered = runPushAur(fx.binaries, fx.bin, { BROWSE_VERSION: "0.4.0", BROWSE_DRY_RUN: "true" })
    expect(tampered.status).toBe(1)
    expect(tampered.stderr).toContain("Checksum mismatch")
  })
})

describe("with-secrets.sh", () => {
  function runWithSecrets(args: string[], bin: string, extraEnv: Record<string, string | undefined>) {
    const env: Record<string, string | undefined> = {
      ...process.env,
      PATH: `${bin}:${process.env.PATH ?? ""}`,
      AWS_ACCESS_KEY_ID: "test-access-key-id",
      AWS_SECRET_ACCESS_KEY: "test-secret-access-key",
      AWS_SESSION_TOKEN: "test-session-token",
      AUR_SSH_PRIVATE_KEY: undefined,
      ...extraEnv,
    }
    for (const key of Object.keys(env)) {
      if (env[key] === undefined) delete env[key]
    }
    return spawnSync("bash", [withSecretsScript, ...args], {
      cwd: repoRoot,
      env: env as Record<string, string>,
      encoding: "utf8",
    })
  }

  function makeAwsStub(secretValue: string) {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "browse-with-secrets-"))
    tempDirs.push(dir)
    const bin = path.join(dir, "bin")
    fs.mkdirSync(bin)
    const secretFile = path.join(dir, "secret.txt")
    fs.writeFileSync(secretFile, secretValue)
    const awsLog = path.join(dir, "aws.log")
    fs.writeFileSync(
      path.join(bin, "aws"),
      [
        "#!/usr/bin/env bash",
        `printf '%s\n' "$*" >> "${awsLog}"`,
        `cat "${secretFile}"`,
        "",
      ].join("\n"),
      { mode: 0o755 },
    )
    return { dir, bin, awsLog }
  }

  test("validates required AWS credentials and CLI arguments", () => {
    const stub = makeAwsStub("ignored\n")

    for (const missing of ["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN"]) {
      const res = runWithSecrets(["AUR_SSH_PRIVATE_KEY=shared/AUR_SSH_KEY", "--", "true"], stub.bin, {
        [missing]: undefined,
      })
      expect(res.status, missing).toBe(1)
      expect(res.stderr, missing).toContain(`${missing} is not set`)
    }

    for (const badArg of ["bad_name=shared/AUR_SSH_KEY", "NOEQUALS", "EMPTY_ID="]) {
      const res = runWithSecrets([badArg, "--", "true"], stub.bin, {})
      expect(res.status, badArg).toBe(1)
      expect(res.stderr, badArg).toContain("Expected NAME=<secret id>")
    }

    const noSep = runWithSecrets(["AUR_SSH_PRIVATE_KEY=shared/AUR_SSH_KEY"], stub.bin, {})
    expect(noSep.status).toBe(1)
    expect(noSep.stderr).toContain("Usage: with-secrets.sh")

    const noCmd = runWithSecrets(["AUR_SSH_PRIVATE_KEY=shared/AUR_SSH_KEY", "--"], stub.bin, {})
    expect(noCmd.status).toBe(1)
    expect(noCmd.stderr).toContain("Usage: with-secrets.sh")
  })

  test("masks multiline secrets line-by-line, drops AWS credentials, and exports only the secret", () => {
    const stub = makeAwsStub(
      "HEADER-LINE\nline-one-secret\n\nline-two-secret\nFOOTER-LINE\n",
    )
    const res = runWithSecrets(
      [
        "AUR_SSH_PRIVATE_KEY=shared/AUR_SSH_KEY",
        "--",
        "bash",
        "-c",
        'printf "KEY=%s\nAWS=%s|%s|%s\nVAL=%s\n" "$AUR_SSH_PRIVATE_KEY" "${AWS_ACCESS_KEY_ID:-unset}" "${AWS_SECRET_ACCESS_KEY:-unset}" "${AWS_SESSION_TOKEN:-unset}" "${value:-unset}"',
      ],
      stub.bin,
      {},
    )
    expect(res.status, `stdout: ${res.stdout}\nstderr: ${res.stderr}`).toBe(0)
    expect(fs.readFileSync(stub.awsLog, "utf8")).toContain(
      "secretsmanager get-secret-value --region us-east-1 --secret-id shared/AUR_SSH_KEY --query SecretString --output text",
    )
    expect(res.stdout).toContain("::add-mask::HEADER-LINE\n")
    expect(res.stdout).toContain("::add-mask::line-one-secret\n")
    expect(res.stdout).toContain("::add-mask::line-two-secret\n")
    expect(res.stdout).toContain("::add-mask::FOOTER-LINE\n")
    expect(res.stdout).not.toContain("::add-mask::\n")
    expect(res.stdout).toContain("AWS=unset|unset|unset\n")
    expect(res.stdout).toContain("VAL=unset\n")
    expect(res.stdout).toContain(
      "KEY=HEADER-LINE\nline-one-secret\n\nline-two-secret\nFOOTER-LINE\n",
    )
  })

  test("rejects empty or None secret values", () => {
    for (const empty of ["", "None\n"]) {
      const stub = makeAwsStub(empty)
      const res = runWithSecrets(["AUR_SSH_PRIVATE_KEY=shared/AUR_SSH_KEY", "--", "true"], stub.bin, {})
      expect(res.status, JSON.stringify(empty)).toBe(1)
      expect(res.stderr, JSON.stringify(empty)).toContain("shared/AUR_SSH_KEY is empty.")
    }
  })
})
