import { describe, expect, test } from "bun:test"
import { browserBrand } from "../src/background/agent-relay/wire"

const UA = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36"

describe("browserBrand", () => {
  test("preserves existing brand names and skips GREASE tokens", () => {
    expect(browserBrand(["Not;A=Brand", "Chromium", "Google Chrome"], UA)).toBe("Chrome")
    expect(browserBrand(["Not(A:Brand", "Chromium", "Microsoft Edge"], UA)).toBe("Edge")
    expect(browserBrand(["Brave", "Chromium"], UA)).toBe("Brave")
    expect(browserBrand(["Brave Browser", "Chromium"], UA)).toBe("Brave")
    expect(browserBrand(["Opera", "Chromium"], UA)).toBe("Opera")
    expect(browserBrand(["Chromium", "Not.A/Brand"], UA)).toBe("Chromium")
    expect(browserBrand([], UA)).toBe("Chrome")
  })

  test("picks any specific brand over generic Chrome or Chromium", () => {
    expect(browserBrand(["Not_A Brand", "Chromium", "Yandex"], UA)).toBe("Yandex")
    expect(browserBrand(["Not/A)Brand", "Chromium", "YaBrowser", "Yowser"], UA)).toBe("YaBrowser")
    expect(browserBrand(["Chromium", "Google Chrome", "Vivaldi"], UA)).toBe("Vivaldi")
    expect(browserBrand(["Chromium", "Thorium"], UA)).toBe("Thorium")
    expect(browserBrand(["Chromium", "Yandex Browser"], UA)).toBe("Yandex")
  })

  test("falls back to non-generic product tokens outside parenthesized UA comments", () => {
    expect(browserBrand(["Chromium"], `${UA} Vivaldi/7.9.3970.64`)).toBe("Vivaldi")
    expect(browserBrand(["Chromium"], UA.replace("Safari", "YaBrowser/26.8.0.0 Safari"))).toBe("YaBrowser")
    expect(browserBrand([], UA.replace("like Gecko", "like Gecko; Foo/1.0"))).toBe("Chrome")
    expect(browserBrand(["Chromium", "Google Chrome"], UA)).toBe("Chrome")
  })
})