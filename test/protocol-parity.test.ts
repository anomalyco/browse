import { describe, expect, test } from "bun:test"
import { protocolParityProblems } from "../scripts/release-check"

describe("extension and Rust relay protocol parity", () => {
  test("shared protocol constants agree and src/ has no imports from cli/", async () => {
    expect(await protocolParityProblems()).toEqual([])
  })
})
