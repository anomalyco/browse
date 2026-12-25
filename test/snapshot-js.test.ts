import { describe, expect, test } from "bun:test"
import { snapshotJsProblems } from "../scripts/gen-snapshot-js"

describe("generated snapshot page scripts", () => {
  test("capture.js and naming.js match rust/crates/browse-page/js/src/", async () => {
    expect(await snapshotJsProblems()).toEqual([])
  })
})
