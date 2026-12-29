export type SnapshotEntry = {
  readonly depth: number
  readonly baseDepth?: number
  readonly key?: string
  readonly parentKeys?: readonly string[]
  readonly role: string
  readonly name: string
  /** `name` is a stand-in (the role, or "List" for a list), not the element's own; the line shows no name. */
  readonly unnamed?: boolean
  /** An empty string must still match. Omit when the ref has no name check, e.g. a label proxy. */
  readonly identityName?: string
  readonly details?: string
  readonly selector?: string
  readonly selectorRole?: string
  /** The element is an `<iframe>`/`<frame>`; its document is captured separately and nested under this entry. */
  readonly iframe?: boolean
  /** The capture root, rendered as an entry of its own; its descendants sit at least one level below it. */
  readonly root?: boolean
  readonly priority: number
}

export type SnapshotCaptureSettings = {
  readonly compact: boolean
  /** Render navigation expanded so `find` can see its controls; `compact` and the diff signature are unchanged. */
  readonly expandNavigation?: boolean
  readonly depth: number
  readonly interactive: boolean
  readonly maxCandidates: number
  readonly maxItems: number
  readonly rootSelector: string | undefined
  readonly rootRole: string | undefined
  readonly rootName: string | undefined
  /** Set for a `within` selector, never for a ref: report an ambiguous or empty root in the snapshot output. */
  readonly reportRootFallback?: boolean
  /**
   * Every candidate (up to `maxCandidates`) in page order instead of the first `maxItems` by priority, for a find
   * query the caller matches against the rendered lines, so a match late in a long page isn't cut.
   */
  readonly findAll?: boolean
  /**
   * Set for a child frame's capture, whose notes are printed only when it has no lines: skip the text note's walk and
   * its geometry reads when it has some. The document a snapshot targets, a `within` frame included, keeps its notes.
   */
  readonly discardNotes?: boolean
}

export type SnapshotCaptureResult = {
  readonly entries: readonly SnapshotEntry[]
  readonly truncated: boolean
  readonly needsSettle?: boolean
  /**
   * Plain sentences describing how the capture scoped itself, shown above the snapshot lines: how a `within` scope
   * resolved, what auto-scoping to `<main>` left outside it, and how much visible plain text no line shows.
   */
  readonly notes?: readonly string[]
}
