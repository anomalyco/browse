import { describe, expect, test } from "bun:test"
import { browserBrand } from "../src/background/agent-relay/wire"

const chrome = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/130.0 Safari/537.36"

describe("browserBrand", () => {
  test("ignores empty hints and UA-CH GREASE punctuation", () => {
    for (const grease of ["Not(A:Brand", "Not;A=Brand", "Not.A/Brand", "Not_A Brand", "Not/A)Brand", "Not A;Brand"]) {
      expect(browserBrand([" ", grease, "Chromium"], chrome)).toBe("Chromium")
    }
    expect(browserBrand(["Notable", "Chromium"], chrome)).toBe("Notable")
  })

  test("prefers the first specific hint regardless of engine order or vendor", () => {
    for (const [hint, name] of [
      ["Microsoft Edge", "Edge"],
      ["Brave Browser", "Brave"],
      ["Brave", "Brave"],
      ["Opera", "Opera"],
      [" Yandex Browser ", "Yandex"],
      ["YaBrowser", "YaBrowser"],
      ["Vivaldi", "Vivaldi"],
      ["Arc", "Arc"],
      ["Google Thorium Browser", "Thorium"],
      ["Microsoft Future Fork Browser", "Future Fork"],
    ]) {
      expect(browserBrand(["Chromium", "Google Chrome", hint, "Other"], `${chrome} Mask/1`)).toBe(name)
    }
  })

  test("uses a distinct product from the UA when hints only expose the engine", () => {
    expect(browserBrand(["Chromium"], `${chrome} YaBrowser/26.8`)).toBe("YaBrowser")
    expect(browserBrand(["Google Chrome", "Chromium"], `${chrome} Vivaldi/7.9`)).toBe("Vivaldi")
    expect(browserBrand([], `${chrome} Thorium/130`)).toBe("Thorium")
    expect(browserBrand([], `${chrome} (Fake/9 (Test/1) More/1) Future/3`)).toBe("Future")
    expect(browserBrand([], "Chrome/1(comment)NewFork/2")).toBe("NewFork")
    expect(browserBrand(["Microsoft Edge"], `${chrome} Vivaldi/7.9`)).toBe("Edge")
  })

  test("falls back to engine hints when the browser masks its identity", () => {
    const generic = `${chrome} Chromium/130 Mobile/1 Version/2 Edg/3 OPR/4 CriOS/5 FxiOS/6 HeadlessChrome/7`
    expect(browserBrand(["Chromium"], generic)).toBe("Chromium")
    expect(browserBrand(["Chromium", "Google Chrome"], generic)).toBe("Chrome")
    expect(browserBrand(["Google Chrome", "Chromium"], chrome)).toBe("Chrome")
    expect(browserBrand([], chrome)).toBe("Chrome")
    expect(browserBrand([], "")).toBe("Chrome")
  })
})
