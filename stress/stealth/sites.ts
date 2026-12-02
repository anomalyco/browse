// Public detector sites for manual real-browser stealth evaluation (never run in CI).
// Keep screenshots as ground truth: third-party detector DOMs rotate over time.

export type DetectorSite = {
  readonly id: string
  readonly url: string
  /** Extra settle time after DOMContentLoaded, for sites that compute verdicts asynchronously. */
  readonly waitMs?: number
  /** Body of an async function evaluated in the page to extract a best-effort verdict. */
  readonly extract: string
}

export const genericExtract = `return { title: document.title, text: document.body ? document.body.innerText.slice(0, 1500) : "" }`

export const defaultSites: readonly DetectorSite[] = [
  {
    id: "sannysoft",
    url: "https://bot.sannysoft.com/",
    waitMs: 4_000,
    extract: `
      const cells = Array.from(document.querySelectorAll("td"))
      const failed = cells.filter((td) => /failed/i.test(td.className)).map((td) => (td.previousElementSibling?.textContent || td.textContent || "").trim().slice(0, 60))
      const warn = cells.filter((td) => /warn/i.test(td.className)).map((td) => (td.previousElementSibling?.textContent || "").trim().slice(0, 60))
      const passed = cells.filter((td) => /passed/i.test(td.className)).length
      return { passed, failed, warn }`,
  },
  {
    id: "browserscan",
    url: "https://www.browserscan.net/bot-detection",
    waitMs: 8_000,
    extract: `
      const text = document.body.innerText
      const result = /Test Results?:?\\s*\\n?\\s*([^\\n]+)/i.exec(text)?.[1]
      const abnormal = Array.from(document.querySelectorAll("*")).filter((el) => el.children.length === 0 && /^(abnormal|bot)$/i.test(el.textContent.trim())).length
      return { result: result || null, abnormalMarks: abnormal, excerpt: text.slice(0, 800) }`,
  },
  {
    id: "creepjs",
    url: "https://abrahamjuliot.github.io/creepjs/",
    waitMs: 15_000,
    extract: `
      const text = document.body.innerText
      const pick = (pattern) => pattern.exec(text)?.[1] ?? null
      return {
        headless: pick(/(\\d+%)\\s*headless/i),
        likeHeadless: pick(/(\\d+%)\\s*like headless/i),
        stealth: pick(/(\\d+%)\\s*stealth/i),
        trustScore: pick(/trust score:?\\s*([\\d.]+%?)/i),
        lies: pick(/lies\\s*\\(?(\\d+)\\)?/i),
      }`,
  },
  {
    id: "rebrowser",
    url: "https://bot-detector.rebrowser.net/",
    waitMs: 6_000,
    extract: `
      const statusOf = { "🟢": "pass", "🔴": "fail", "🟡": "warn", "🟠": "warn", "⚪": "not triggered" }
      const rows = Array.from(document.querySelectorAll("tbody tr, tr")).map((tr) => Array.from(tr.cells, (cell) => cell.innerText.trim().replace(/\\s+/g, " ")))
      const tests = rows.filter((cells) => cells.length >= 3 && /^\\p{Extended_Pictographic}/u.test(cells[0])).map((cells) => {
        const emoji = Object.keys(statusOf).find((key) => cells[0].startsWith(key))
        return { test: cells[0].replace(/^[\\p{Extended_Pictographic}\\uFE0F\\s]+/u, ""), status: emoji ? statusOf[emoji] : cells[0].slice(0, 2), detail: cells[2].slice(0, 160) }
      })
      const unique = tests.filter((entry, index) => tests.findIndex((other) => other.test === entry.test) === index)
      return { failed: unique.filter((entry) => entry.status === "fail" || entry.status === "warn").map((entry) => entry.test), passed: unique.filter((entry) => entry.status === "pass").length, tests: unique }`,
  },
  {
    id: "brotector",
    url: "https://kaliiiiiiiiii.github.io/brotector/?crash=false",
    waitMs: 6_000,
    extract: `
      const text = document.body ? document.body.innerText : ""
      return { title: document.title, detections: text.slice(0, 1000) }`,
  },
  {
    id: "botd",
    url: "https://fingerprintjs.github.io/BotD/",
    waitMs: 6_000,
    extract: `
      const text = document.body ? document.body.innerText : ""
      return { bot: /bot\\s*[:=]\\s*(true|false)/i.exec(text)?.[1] ?? null, excerpt: text.slice(0, 800) }`,
  },
  {
    id: "deviceandbrowserinfo",
    url: "https://deviceandbrowserinfo.com/are_you_a_bot",
    waitMs: 6_000,
    extract: `
      const text = document.body.innerText
      const flagged = Array.from(text.matchAll(/"(\\w+)":\\s*true/g), (match) => match[1])
      return { verdict: /You are (?:a )?(human|bot)/i.exec(text)?.[0] ?? null, flagged }`,
  },
  {
    id: "incolumitas",
    url: "https://bot.incolumitas.com/",
    waitMs: 8_000,
    extract: `
      const text = document.body ? document.body.innerText : ""
      return {
        behavioralScore: /behavioral[^\\d]*([01]\\.\\d+)/i.exec(text)?.[1] ?? null,
        excerpt: text.slice(0, 1000),
      }`,
  },
  {
    id: "pixelscan",
    url: "https://pixelscan.net/fingerprint-check",
    waitMs: 15_000,
    extract: `
      const text = document.body.innerText
      const card = (label) => new RegExp("([^\\\\n]+)\\\\n+" + label + "\\\\n").exec(text)?.[1]?.trim() ?? null
      return { consistent: /fingerprint is\\s*(consistent|inconsistent)/i.exec(text)?.[1] ?? null, proxy: card("Proxy"), masking: card("Fingerprint"), bot: card("Bot check") }`,
  },
  {
    id: "pixelscan-bot",
    url: "https://pixelscan.net/bot-check",
    waitMs: 12_000,
    extract: `
      const text = document.body.innerText
      const card = (label) => new RegExp(label + "\\\\n+([^\\\\n]+)").exec(text)?.[1]?.trim() ?? null
      const banner = Array.from(document.querySelectorAll("h1, h2, h3, p, span, div")).find((el) => el.children.length === 0 && /^(You'?re .*human|Bot Behavior Detected)/i.test(el.textContent.trim()) && el.checkVisibility({ opacityProperty: true, visibilityProperty: true }))
      return { verdict: banner ? banner.textContent.trim() : null, navigator: card("Navigator"), webdriver: card("Webdriver"), cdp: card("CDP"), userAgent: card("User Agent") }`,
  },
  {
    id: "fingerprint-demo",
    url: "https://demo.fingerprint.com/playground",
    waitMs: 12_000,
    extract: `
      const text = document.body.innerText
      const signal = (label) => new RegExp(label + "\\\\t?\\\\n([^\\\\n]+)").exec(text)?.[1]?.trim() ?? null
      return { bot: signal("Bot"), tampering: signal("Browser Tampering"), devtools: signal("Developer Tools"), virtualMachine: signal("Virtual Machine"), suspectScore: signal("Suspect Score") }`,
  },
  {
    id: "recaptcha-v3",
    url: "https://antcpt.com/score_detector/",
    waitMs: 8_000,
    extract: `
      const text = document.body.innerText
      return { score: /score is:?\\s*([\\d.]+)/i.exec(text)?.[1] ?? null, excerpt: text.slice(0, 400) }`,
  },
  {
    id: "browserleaks-tls",
    url: "https://tls.browserleaks.com/json",
    waitMs: 4_000,
    extract: `
      try {
        const j = JSON.parse(document.body.innerText)
        return { ja3_hash: j.ja3_hash ?? null, ja4: j.ja4 ?? null, akamai_hash: j.akamai_hash ?? null, user_agent: j.user_agent ?? null }
      } catch {
        return { excerpt: (document.body ? document.body.innerText : "").slice(0, 600) }
      }`,
  },
  {
    id: "browserleaks-js",
    url: "https://browserleaks.com/javascript",
    waitMs: 5_000,
    extract: `
      const text = document.body ? document.body.innerText : ""
      return { webdriver: /webdriver\\s+([^\\n]+)/i.exec(text)?.[1] ?? null, excerpt: text.slice(0, 800) }`,
  },
  {
    id: "cloudcruise-turnstile",
    url: "https://demo.cloudcruise.com/",
    waitMs: 8_000,
    extract: genericExtract,
  },
]
