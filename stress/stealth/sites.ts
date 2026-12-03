// Public detector & vendor-demo sites for manual real-browser stealth evaluation (never run in CI).
// Keep screenshots as ground truth: third-party detector DOMs rotate over time.

export type DetectorSite = {
  readonly id: string
  readonly url: string
  /** Optional provider/category label for grouping in reports. */
  readonly vendor?: string
  /** Extra settle time after DOMContentLoaded, for sites that compute verdicts asynchronously. */
  readonly waitMs?: number
  /** Body of an async function evaluated in the page to extract a best-effort verdict. */
  readonly extract: string
}

/**
 * Shared vendor-signal + outcome extractor used for WAF/bot-protection demo pages and custom `--sites-file` URLs.
 * Reports which anti-bot vendors actually armed scripts/cookies on the page and whether the page served content,
 * showed an interactive/JS challenge, or returned a block wall.
 */
export const vendorProbeExtract = `
  const title = document.title || ""
  const text = document.body ? document.body.innerText : ""
  const html = document.documentElement ? document.documentElement.innerHTML : ""
  const scripts = Array.from(document.querySelectorAll("script[src]"), (s) => s.getAttribute("src") || "")
  const iframes = Array.from(document.querySelectorAll("iframe[src]"), (f) => f.getAttribute("src") || "")
  const resources = performance.getEntriesByType("resource").map((r) => r.name)
  const urls = [...scripts, ...iframes, ...resources].join("\\n")
  const cookies = (() => { try { return document.cookie || "" } catch { return "" } })()

  const vendors = []
  if (/js\\.datadome\\.co|captcha-delivery\\.com|datado\\.me/i.test(urls) || /(?:^|;\\s*)(datadome|dd_s|dd_cookie_test)=/i.test(cookies)) vendors.push("datadome")
  if (/challenges\\.cloudflare\\.com|cdn-cgi\\/challenge-platform|turnstile/i.test(urls) || /(?:^|;\\s*)(cf_clearance|__cf_bm|__cflb)=/i.test(cookies)) vendors.push("cloudflare")
  if (/\\/akam\\/|ak\\.bmpsdk|akamaihd\\.net\\/sensor|sec-cpt/i.test(urls) || /(?:^|;\\s*)(_abck|bm_sz|ak_bmsc|bm_sv)=/i.test(cookies)) vendors.push("akamai")
  if (/px-cdn|px-cloud|px-captcha|perimeterx|human-security/i.test(urls) || /(?:^|;\\s*)_px/i.test(cookies)) vendors.push("perimeterx")
  if (/_Incapsula_Resource/i.test(urls) || /(?:^|;\\s*)(visid_incap_|incap_ses_)/i.test(cookies)) vendors.push("imperva")
  if (/kpsdk|ips\\.js/i.test(urls) || /kpsdk/i.test(html)) vendors.push("kasada")
  if (/awswaf\\.com|aws-waf-token/i.test(urls) || /awswaf-captcha/i.test(html)) vendors.push("aws-waf")
  if (/arkoselabs\\.com|funcaptcha\\.com/i.test(urls)) vendors.push("arkose")
  if (/hcaptcha\\.com/i.test(urls)) vendors.push("hcaptcha")
  if (/google\\.com\\/recaptcha|recaptcha\\.net/i.test(urls)) vendors.push("recaptcha")

  const blockSignals = []
  if (/just a moment|checking your browser|verify you are human/i.test(title + " " + text)) blockSignals.push("cloudflare-challenge")
  if (/attention required|sorry, you have been blocked/i.test(title + " " + text)) blockSignals.push("cloudflare-block")
  if (/captcha-delivery\\.com/i.test(urls) || /datadome|please enable js and disable any ad blocker/i.test(text)) blockSignals.push("datadome-challenge")
  if (/access denied/i.test(title) && /reference #/i.test(text)) blockSignals.push("akamai-block")
  if (/access to this page has been denied|press & hold/i.test(title + " " + text)) blockSignals.push("perimeterx-challenge")
  if (/incapsula incident id/i.test(text)) blockSignals.push("imperva-block")

  const outcome = blockSignals.some((s) => s.endsWith("-block"))
    ? "blocked"
    : blockSignals.length > 0
      ? "challenged"
      : text.trim().length > 40
        ? "served"
        : "empty"

  return { outcome, vendors, blockSignals, title, excerpt: text.trim().slice(0, 400) }
`

export const genericExtract = vendorProbeExtract

export const defaultSites: readonly DetectorSite[] = [
  // ---- Fingerprint & automation-channel detectors ---------------------------------------------------
  {
    id: "sannysoft",
    vendor: "fingerprint",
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
    vendor: "fingerprint",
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
    vendor: "fingerprint",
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
    vendor: "cdp",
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
    vendor: "cdp",
    url: "https://kaliiiiiiiiii.github.io/brotector/?crash=false",
    waitMs: 6_000,
    extract: `
      const text = document.body ? document.body.innerText : ""
      return { title: document.title, detections: text.slice(0, 1000) }`,
  },
  {
    id: "botd",
    vendor: "fingerprintjs",
    url: "https://fingerprintjs.github.io/BotD/",
    waitMs: 6_000,
    extract: `
      const text = document.body ? document.body.innerText : ""
      return { bot: /bot\\s*[:=]\\s*(true|false)/i.exec(text)?.[1] ?? null, excerpt: text.slice(0, 800) }`,
  },
  {
    id: "deviceandbrowserinfo",
    vendor: "datadome-research",
    url: "https://deviceandbrowserinfo.com/are_you_a_bot",
    waitMs: 6_000,
    extract: `
      const text = document.body.innerText
      const flagged = Array.from(text.matchAll(/"(\\w+)":\\s*true/g), (match) => match[1])
      return { verdict: /You are (?:a )?(human|bot)/i.exec(text)?.[0] ?? null, flagged }`,
  },
  {
    id: "incolumitas",
    vendor: "behavioral",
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
    vendor: "fingerprint",
    url: "https://pixelscan.net/fingerprint-check",
    waitMs: 15_000,
    extract: `
      const text = document.body.innerText
      const card = (label) => new RegExp("([^\\\\n]+)\\\\n+" + label + "\\\\n").exec(text)?.[1]?.trim() ?? null
      return { consistent: /fingerprint is\\s*(consistent|inconsistent)/i.exec(text)?.[1] ?? null, proxy: card("Proxy"), masking: card("Fingerprint"), bot: card("Bot check") }`,
  },
  {
    id: "pixelscan-bot",
    vendor: "fingerprint",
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
    vendor: "fingerprintjs",
    url: "https://demo.fingerprint.com/playground",
    waitMs: 12_000,
    extract: `
      const text = document.body.innerText
      const signal = (label) => new RegExp(label + "\\\\t?\\\\n([^\\\\n]+)").exec(text)?.[1]?.trim() ?? null
      return { bot: signal("Bot"), tampering: signal("Browser Tampering"), devtools: signal("Developer Tools"), virtualMachine: signal("Virtual Machine"), suspectScore: signal("Suspect Score") }`,
  },
  {
    id: "fingerprint-scan",
    vendor: "datadome",
    url: "https://fingerprint-scan.com/",
    waitMs: 8_000,
    extract: vendorProbeExtract,
  },
  {
    id: "browserleaks-tls",
    vendor: "tls",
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
    vendor: "fingerprint",
    url: "https://browserleaks.com/javascript",
    waitMs: 5_000,
    extract: `
      const text = document.body ? document.body.innerText : ""
      return { webdriver: /webdriver\\s+([^\\n]+)/i.exec(text)?.[1] ?? null, excerpt: text.slice(0, 800) }`,
  },

  // ---- Bot-protection & WAF provider demos ----------------------------------------------------------
  {
    id: "datadome-home",
    vendor: "datadome",
    url: "https://datadome.co/",
    waitMs: 8_000,
    extract: vendorProbeExtract,
  },
  {
    id: "datadome-vercel",
    vendor: "datadome",
    url: "https://edge-functions-bot-protection-datadome.vercel.app/",
    waitMs: 8_000,
    extract: vendorProbeExtract,
  },
  {
    id: "akamai-datashield",
    vendor: "akamai",
    url: "https://akamai.datashield.co/",
    waitMs: 8_000,
    extract: vendorProbeExtract,
  },
  {
    id: "cloudflare-challenge",
    vendor: "cloudflare",
    url: "https://www.scrapingcourse.com/cloudflare-challenge",
    waitMs: 10_000,
    extract: vendorProbeExtract,
  },
  {
    id: "antibot-challenge",
    vendor: "antibot",
    url: "https://www.scrapingcourse.com/antibot-challenge",
    waitMs: 8_000,
    extract: vendorProbeExtract,
  },
  {
    id: "nowsecure",
    vendor: "cloudflare",
    url: "https://nowsecure.nl/",
    waitMs: 8_000,
    extract: vendorProbeExtract,
  },
  {
    id: "cloudcruise-turnstile",
    vendor: "cloudflare-aws-recaptcha",
    url: "https://demo.cloudcruise.com/",
    waitMs: 8_000,
    extract: vendorProbeExtract,
  },
  {
    id: "recaptcha-v3",
    vendor: "recaptcha",
    url: "https://antcpt.com/score_detector/",
    waitMs: 8_000,
    extract: `
      const text = document.body.innerText
      return { score: /score is:?\\s*([\\d.]+)/i.exec(text)?.[1] ?? null, excerpt: text.slice(0, 400) }`,
  },
  {
    id: "recaptcha-v2",
    vendor: "recaptcha",
    url: "https://www.google.com/recaptcha/api2/demo",
    waitMs: 6_000,
    extract: vendorProbeExtract,
  },
  {
    id: "hcaptcha-demo",
    vendor: "hcaptcha",
    url: "https://accounts.hcaptcha.com/demo",
    waitMs: 6_000,
    extract: vendorProbeExtract,
  },
]
