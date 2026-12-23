import { describe, expect, test } from "bun:test"
import { browserBrand } from "../src/background/agent-relay/wire"

// The name the extension's hello gives its browser, from the client hint brands and the user agent.

const UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36"

describe("browserBrand", () => {
  test("keeps the browsers it already knew", () => {
    expect(browserBrand(["Not;A=Brand", "Chromium", "Google Chrome"], UA)).toBe("Chrome")
    expect(browserBrand(["Chromium", "Microsoft Edge"], UA)).toBe("Edge")
    expect(browserBrand(["Brave", "Chromium"], UA)).toBe("Brave")
    expect(browserBrand(["Opera", "Chromium"], UA)).toBe("Opera")
    expect(browserBrand(["Chromium", "Not.A/Brand"], UA)).toBe("Chromium")
    expect(browserBrand([], UA)).toBe("Chrome")
  })

  test("names Yandex Browser by its brand or user agent", () => {
    expect(browserBrand(["Not;A=Brand", "Chromium", "YaBrowser", "Yowser"], UA)).toBe("Yandex")
    expect(browserBrand(["Chromium", "Yandex"], UA)).toBe("Yandex")
    expect(browserBrand(["Chromium"], UA.replace("Safari", "YaBrowser/26.8.0.0 Safari"))).toBe("Yandex")
  })

  test("names Vivaldi when it shows its brand, even behind a masked one", () => {
    expect(browserBrand(["Chromium", "Google Chrome", "Vivaldi"], UA)).toBe("Vivaldi")
    expect(browserBrand(["Chromium", "Microsoft Edge", "Vivaldi"], UA)).toBe("Vivaldi")
    expect(browserBrand(["Chromium", "Google Chrome"], `${UA} Vivaldi/7.9.3970.64`)).toBe("Vivaldi")
    // Masked as Chrome by default: indistinguishable, so Chrome.
    expect(browserBrand(["Chromium", "Google Chrome"], UA)).toBe("Chrome")
  })
})
