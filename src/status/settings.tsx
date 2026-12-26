// The settings page (settings.html, the extension's options page), laid out like the desktop app's settings: the
// connection's state in a card of its own at the top, then a titled section per group of settings (this browser, agent
// tabs, agent input, handoffs, labs, updates), each a card with a row per setting, then an Advanced section, closed
// until opened, for the relay's address and pairing code, reconnect and diagnostics. Each row is a chrome.storage.local
// key the background reads when it needs it (or sends to the relay, for input); a setting the relay's environment fixes
// is shown as such.
import { createSignal, Show, type JSX } from "solid-js"
import { render } from "solid-js/web"
import { Button } from "@opencode/ui/button"
import { Icon } from "@opencode/ui/icon"
import { Select } from "@opencode/ui/select"
import { Switch } from "@opencode/ui/switch"
import { TextInput } from "@opencode/ui/text-input"
import { Tooltip } from "@opencode/ui/tooltip"
import { showToast, Toast } from "@opencode/ui/toast"
import {
  AGENT_DIAGNOSTICS,
  AGENT_GROUPING_KEY,
  AGENT_GROUP_COLLAPSE_KEY,
  AGENT_WINDOW_KEY,
  BROWSER_NAME_KEY,
  HANDOFF_NOTIFICATIONS_KEY,
  HUMAN_INPUT_KEY,
  IDLE_MINUTES_KEY,
  LABS_HOLD_KEY,
  LABS_INPUT_FRAME_KEY,
  LABS_KEY_LAYOUTS_KEY,
  LABS_PAGE_IN_RESULTS_KEY,
  LABS_PDF_KEY,
  LABS_PROFILE_NAMES_KEY,
  LABS_RESTRICT_TABS_KEY,
  LABS_SHIFT_ENTER_KEY,
  LABS_STALE_SNAPSHOT_KEY,
  MUTE_TABS_KEY,
  agentGroupCollapse,
  agentGrouping,
  agentWindowPlacement,
  cliUpdateNotice,
  handoffNotifications,
  humanInput,
  idleMinutesSetting,
  labToggle,
  muteTabs,
  selfUpdatingInstall,
  type AgentGroupCollapse,
  type AgentGrouping,
  type AgentRelayState,
  type AgentWindowPlacement,
  type AutoUpdateMode,
  type RelayLab,
} from "../shared/protocol"
import { unpackedExtensionId } from "../agent-relay/protocol"
import { cleanupToast, cliUpdateText, describeStatus } from "./describe"
import { RelayForm } from "./relay-form"
import { applyColorScheme, Brand, CopyBox, createRelay, createStored, Note, Rich } from "./ui"
import "./settings.css"

const capitalized = (text: string) => text.charAt(0).toUpperCase() + text.slice(1)

function Settings() {
  const relay = createRelay()
  const state = relay.state

  const [agentWindow, setAgentWindow] = createStored(AGENT_WINDOW_KEY, agentWindowPlacement)
  const [grouping, setGrouping] = createStored(AGENT_GROUPING_KEY, agentGrouping)
  const [collapse, setCollapse] = createStored(AGENT_GROUP_COLLAPSE_KEY, agentGroupCollapse)
  const [idle, setIdle] = createStored(IDLE_MINUTES_KEY, idleMinutesSetting)
  const [muted, setMuted] = createStored(MUTE_TABS_KEY, muteTabs)
  const [human, setHuman] = createStored(HUMAN_INPUT_KEY, humanInput)
  const [notifications, setNotifications] = createStored(HANDOFF_NOTIFICATIONS_KEY, handoffNotifications)
  const [labsPdf, setLabsPdf] = createStored(LABS_PDF_KEY, labToggle)
  const [labsProfileNames, setLabsProfileNames] = createStored(LABS_PROFILE_NAMES_KEY, labToggle)
  const [labsHold, setLabsHold] = createStored(LABS_HOLD_KEY, labToggle)
  const [labsStaleSnapshot, setLabsStaleSnapshot] = createStored(LABS_STALE_SNAPSHOT_KEY, labToggle)
  const [labsRestrictTabs, setLabsRestrictTabs] = createStored(LABS_RESTRICT_TABS_KEY, labToggle)
  const [labsInputFrame, setLabsInputFrame] = createStored(LABS_INPUT_FRAME_KEY, labToggle)
  const [labsPageInResults, setLabsPageInResults] = createStored(LABS_PAGE_IN_RESULTS_KEY, labToggle)
  const [labsKeyLayouts, setLabsKeyLayouts] = createStored(LABS_KEY_LAYOUTS_KEY, labToggle)
  const [labsShiftEnter, setLabsShiftEnter] = createStored(LABS_SHIFT_ENTER_KEY, labToggle)
  // A Labs feature OPENCODE_BROWSER_LABS turns on in the relay: shown on, and fixed.
  const labFixed = (lab: RelayLab) => (state()?.overrides?.labs?.includes(lab) ? "OPENCODE_BROWSER_LABS" : undefined)
  const [storedName] = createStored(BROWSER_NAME_KEY, (value) => (typeof value === "string" ? value : ""))

  // The name saves when the field loses focus or on Enter, not on every key: each change reconnects to the relay.
  const saveName = (typed: string) => {
    const next = typed.trim().slice(0, 60)
    if (next === storedName()) return
    void (next ? chrome.storage.local.set({ [BROWSER_NAME_KEY]: next }) : chrome.storage.local.remove(BROWSER_NAME_KEY))
  }

  const reconnect = () => relay.send({ type: "agents.reconnect" })

  // "Close agent tabs" says what it did once the worker answers: tabs in use, playing audio or busy stay open.
  let closingTabs = false
  const closeAgentTabs = () => {
    closingTabs = true
    relay.send({ type: "tabs.cleanup" })
  }
  relay.onMessage((message) => {
    if (!closingTabs || (message && message.type !== "tabs.cleanup.result")) return
    closingTabs = false
    if (!message) return void showToast({ title: "Couldn't close agent tabs", description: "Try again.", variant: "error" })
    showToast(cleanupToast(message.closed, message.left))
  })

  const action = () => primaryAction(state())

  // The pairing code fields live in Advanced; the pair action opens it and brings them into view.
  const [advancedOpen, setAdvancedOpen] = createSignal(false)
  let advanced!: HTMLElement
  const openAdvanced = () => {
    setAdvancedOpen(true)
    requestAnimationFrame(() => advanced.scrollIntoView({ block: "nearest", behavior: "smooth" }))
  }

  const copyDiagnostics = () =>
    void chrome.runtime
      .sendMessage({ action: AGENT_DIAGNOSTICS })
      .then((response: { text?: string } | undefined) => navigator.clipboard.writeText(response?.text ?? "No diagnostics."))
      .then(() => showToast({ title: "Diagnostics copied", description: "Paste them into a bug report.", variant: "success" }))

  return (
    <main class="settings">
      <Brand
        end={
          <a class="link" href={chrome.runtime.getURL("onboarding.html")}>
            Setup guide
          </a>
        }
      />

      <section class="status-card" data-state={state()?.status ?? "connecting"} aria-live="polite">
        <div class="status-line">
          <span class="dot" aria-hidden="true" />
          <div class="status-text">
            <h1 class="status-title">{statusText(state())}</h1>
            <Show when={statusDetail(state())}>
              {(detail) => (
                <p class="status-sub">
                  <Rich text={detail()} />
                </p>
              )}
            </Show>
          </div>
          <Show when={action()}>
            {(kind) => (
              <Button
                variant="neutral"
                icon={kind() === "reconnect" ? "refresh" : undefined}
                onClick={kind() === "pair" ? openAdvanced : reconnect}
              >
                {kind() === "pair" ? "Pair with a code" : "Reconnect"}
              </Button>
            )}
          </Show>
        </div>
        <Show when={cliUpdateNotice(state()?.autoUpdate)}>
          {(notice) => (
            <Note tone="warn">
              <Rich text={cliUpdateText(notice())} />
            </Note>
          )}
        </Show>
        <Show when={state()?.update}>
          {(update) => (
            <div class="status-update">
              <p class="status-sub">{capitalized(update().summary)}. Run this in a terminal, or ask your agent to update browse:</p>
              <CopyBox text={update().command} />
            </div>
          )}
        </Show>
      </section>

      <Section title="This browser">
        <Row
          label="Name for agents"
          description="When several browsers connect to one relay, agents pick one by this name. Leave it empty to use the default."
        >
          <TextInput
            value={storedName()}
            onBlur={(event) => saveName(event.currentTarget.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter") event.currentTarget.blur()
            }}
            maxlength={60}
            placeholder={state()?.browser?.name ?? "Browser and computer"}
            aria-label="Name for agents"
            autocomplete="off"
            spellcheck={false}
          />
        </Row>
      </Section>

      <Section title="Agent tabs">
        <Row
          label="Open agent tabs in a separate window"
          description="Off: they open in the background of the window you're using."
          fixedBy={state()?.overrides?.agentWindow && "OPENCODE_BROWSER_AGENT_WINDOW"}
        >
          <Switch
            hideLabel
            disabled={state()?.overrides?.agentWindow !== undefined}
            checked={(state()?.overrides?.agentWindow ?? agentWindow()) === "separate"}
            onChange={(on) => setAgentWindow((on ? "separate" : "current") satisfies AgentWindowPlacement)}
          >
            Open agent tabs in a separate window
          </Switch>
        </Row>
        <Row label="Group agent tabs" description="Keeps the tabs agents open together in a tab group.">
          <Choice options={groupingOptions} value={grouping()} onChange={(value) => setGrouping(value)} />
        </Row>
        <Row label="Collapse agent tab groups" description="Folds agent tab groups away while you're on one of your own tabs.">
          <Switch
            hideLabel
            checked={collapse() === "auto"}
            onChange={(on) => setCollapse((on ? "auto" : "off") satisfies AgentGroupCollapse)}
          >
            Collapse agent tab groups
          </Switch>
        </Row>
        <Row
          label="Close idle agent tabs"
          description="A tab stays open while a script or recording runs in it, or while it waits for you."
        >
          <Choice options={idleOptions} value={String(idle())} onChange={(value) => setIdle(Number(value))} />
        </Row>
        <Row label="Mute agent tabs" description="Nothing plays from a tab an agent opened.">
          <Switch hideLabel checked={muted() === "on"} onChange={(on) => setMuted(on ? "on" : "off")}>
            Mute agent tabs
          </Switch>
        </Row>
      </Section>

      <Section title="Agent input">
        <Row
          label="Human-like input"
          description="Curved mouse paths, paced typing and scrolling. Off is faster, but easier for sites to flag as a bot."
          fixedBy={state()?.overrides?.humanInput && "OPENCODE_BROWSER_HUMAN_INPUT"}
        >
          <Switch
            hideLabel
            disabled={state()?.overrides?.humanInput !== undefined}
            checked={(state()?.overrides?.humanInput ?? human()) === "on"}
            onChange={(on) => setHuman(on ? "on" : "off")}
          >
            Human-like input
          </Switch>
        </Row>
      </Section>

      <Section title="Handoffs">
        <Row
          label="Notify me on every handoff"
          description="A system notification as well as the card on the page. Off: only on recorded tabs, where there's no card."
        >
          <Switch hideLabel checked={notifications() === "always"} onChange={(on) => setNotifications(on ? "always" : "recording")}>
            Notify me on every handoff
          </Switch>
        </Row>
      </Section>

      <Section title="Labs">
        <Row
          label="Save pages as PDF"
          description="Experimental. Lets agents save a tab as a PDF file, laid out as the browser prints it. Restart your agent after turning it on."
          fixedBy={labFixed("pdf")}
        >
          <Switch
            hideLabel
            disabled={labFixed("pdf") !== undefined}
            checked={labFixed("pdf") !== undefined || labsPdf() === "on"}
            onChange={(on) => setLabsPdf(on ? "on" : "off")}
          >
            Save pages as PDF
          </Switch>
        </Row>
        <Row
          label="Name this browser after its profile"
          description="Experimental. When “Name for agents” is empty and the relay runs on this computer, agents see this browser by its profile, like Chrome – Work, instead of Chrome on your computer. Its id changes once."
        >
          <Switch
            hideLabel
            checked={labsProfileNames() === "on"}
            onChange={(on) => setLabsProfileNames(on ? "on" : "off")}
          >
            Name this browser after its profile
          </Switch>
        </Row>
        <Row
          label="Press and hold"
          description="Experimental. Lets agents keep the mouse button pressed for up to 30 seconds before letting go, for buttons that only act on a long press."
          fixedBy={labFixed("hold")}
        >
          <Switch
            hideLabel
            disabled={labFixed("hold") !== undefined}
            checked={labFixed("hold") !== undefined || labsHold() === "on"}
            onChange={(on) => setLabsHold(on ? "on" : "off")}
          >
            Press and hold
          </Switch>
        </Row>
        <Row
          label="Fresh snapshot on stale refs"
          description="Experimental. When the page changed and an agent's ref no longer points at the same element, the failed action also returns a new snapshot, so the agent can retry without asking for one."
          fixedBy={labFixed("staleSnapshot")}
        >
          <Switch
            hideLabel
            disabled={labFixed("staleSnapshot") !== undefined}
            checked={labFixed("staleSnapshot") !== undefined || labsStaleSnapshot() === "on"}
            onChange={(on) => setLabsStaleSnapshot(on ? "on" : "off")}
          >
            Fresh snapshot on stale refs
          </Switch>
        </Row>
        <Row
          label="Narrow an open tab's sites"
          description="Experimental. An agent can limit a tab that's already open, including one you lent, to fewer sites. It can only narrow the list, never widen it, and only when the page you're on is in it. After that, leaving the list is stopped or sends the tab to a blank page, even from your own click or a form that redirects, and what was on the page can be lost. A lent tab drops the list when you take it back."
          fixedBy={labFixed("restrictTabs")}
        >
          <Switch
            hideLabel
            disabled={labFixed("restrictTabs") !== undefined}
            checked={labFixed("restrictTabs") !== undefined || labsRestrictTabs() === "on"}
            onChange={(on) => setLabsRestrictTabs(on ? "on" : "off")}
          >
            Narrow an open tab's sites
          </Switch>
        </Row>
        <Row
          label="Iframe option for input tools"
          description="Experimental. Agents can name the iframe an element is in when they click, fill, type, press, select or hover, the same way they already can when running JavaScript, instead of writing one long selector that steps into the iframe."
          fixedBy={labFixed("inputFrame")}
        >
          <Switch
            hideLabel
            disabled={labFixed("inputFrame") !== undefined}
            checked={labFixed("inputFrame") !== undefined || labsInputFrame() === "on"}
            onChange={(on) => setLabsInputFrame(on ? "on" : "off")}
          >
            Iframe option for input tools
          </Switch>
        </Row>
        <Row
          label="Page with action results"
          description="Experimental. After an agent opens a page, clicks, fills, types or hovers, it gets an outline of the page back (only what changed, when it saw the page before), and an action that can't find or reach its element says what's on the page instead. The agent needs fewer steps to look at the page. Tabs you lent, read-only tabs and tabs waiting on you are left out, and so are field values and what's inside iframes."
          fixedBy={labFixed("pageInResults")}
        >
          <Switch
            hideLabel
            disabled={labFixed("pageInResults") !== undefined}
            checked={labFixed("pageInResults") !== undefined || labsPageInResults() === "on"}
            onChange={(on) => setLabsPageInResults(on ? "on" : "off")}
          >
            Page with action results
          </Switch>
        </Row>
        <Row
          label="Type Cyrillic and Greek as keys"
          description="Experimental. When agents type Russian, Ukrainian, Belarusian, Kazakh or Greek letters, each one is a key press on the key it has on that language's standard keyboard, like the English letters are, instead of text pasted in without key presses. Accented letters are still pasted in."
          fixedBy={labFixed("keyLayouts")}
        >
          <Switch
            hideLabel
            disabled={labFixed("keyLayouts") !== undefined}
            checked={labFixed("keyLayouts") !== undefined || labsKeyLayouts() === "on"}
            onChange={(on) => setLabsKeyLayouts(on ? "on" : "off")}
          >
            Type Cyrillic and Greek as keys
          </Switch>
        </Row>
        <Row
          label="Shift+Enter for new lines"
          description="Experimental. Agents can ask to type each line break as Shift+Enter instead of Enter, so a message with several lines or paragraphs goes into a web chat as one draft instead of being sent at the first line."
          fixedBy={labFixed("shiftEnter")}
        >
          <Switch
            hideLabel
            disabled={labFixed("shiftEnter") !== undefined}
            checked={labFixed("shiftEnter") !== undefined || labsShiftEnter() === "on"}
            onChange={(on) => setLabsShiftEnter(on ? "on" : "off")}
          >
            Shift+Enter for new lines
          </Switch>
        </Row>
      </Section>

      <Show when={selfUpdatingInstall(state()?.autoUpdate) && state()?.autoUpdate}>
        {(autoUpdate) => (
          <Section title="Updates">
            {/* Off only tells: the relay keeps checking and these pages say when browse is out of date. Turning updates off
                altogether is left to OPENCODE_BROWSER_AUTO_UPDATE. */}
            <Row
              label="Automatic updates"
              description={[updateFacts(autoUpdate()), "Off: browse tells you here when a new version is out."].filter(Boolean).join(" ")}
              fixedBy={autoUpdate().overriddenBy}
            >
              <Switch
                hideLabel
                disabled={autoUpdate().overriddenBy !== undefined}
                checked={(autoUpdate().overriddenBy ? autoUpdate().effective : autoUpdate().mode) === "on"}
                onChange={(on) => relay.send({ type: "autoUpdate.set", mode: on ? "on" : "notify" })}
              >
                Automatic updates
              </Switch>
            </Row>
          </Section>
        )}
      </Show>

      {/* A section heading with no card that is a button, as in the desktop app's Browser settings: the summary while
          closed, then the chevron. */}
      <section class="settings-section" ref={advanced}>
        <h2 class="settings-section-title">
          <button type="button" class="advanced-toggle" aria-expanded={advancedOpen()} onClick={() => setAdvancedOpen(!advancedOpen())}>
            <span class="advanced-title">Advanced</span>
            <Show when={!advancedOpen()}>
              <span class="advanced-hint">Relay address, pairing code, diagnostics</span>
            </Show>
            <span class="advanced-chevron">
              <Icon name={advancedOpen() ? "outline-chevron-down" : "outline-chevron-right"} />
            </span>
          </button>
        </h2>
        <Show when={advancedOpen()}>
          <div class="settings-list advanced-body">
            <Show when={state()}>
              {(current) => (
                <p class="advanced-status" data-state={state()?.status}>
                  <span class="dot" aria-hidden="true" />
                  <span>
                    <Rich text={describeStatus(current(), chrome.runtime.id === unpackedExtensionId)} />
                  </span>
                </p>
              )}
            </Show>
            <RelayForm relay={relay} />
            <p class="row-desc">
              <Rich text="The relay runs on this computer unless your agent runs on another one: run `browse set hostname 0.0.0.0` there, then enter that computer's Tailscale IP or name. A pairing code is only needed for a new relay, or after this browser was unpaired: run `browse pair` on the relay's computer. It works once, within 10 minutes." />
            </p>
            <div class="actions">
              <Button variant="neutral" icon="refresh" onClick={reconnect}>
                Reconnect
              </Button>
              <Button
                variant="neutral"
                onClick={closeAgentTabs}
              >
                Close agent tabs
              </Button>
              <Button variant="neutral" icon="copy" onClick={copyDiagnostics}>
                Copy diagnostics
              </Button>
            </div>
            <p class="advanced-id">
              Extension ID <code>{chrome.runtime.id}</code>
            </p>
          </div>
        </Show>
      </section>

      <footer class="settings-foot">
        Agents open their own tabs. To share one of yours, click the browse button on it. The debugging bar's button
        (Cancel or OK) disconnects browse from every tab; click the browse button on a tab to lend it again.
      </footer>
      <Toast.Region />
    </main>
  )
}

const groupingOptions: { value: AgentGrouping; label: string }[] = [
  { value: "shared", label: "One group for all agents" },
  { value: "session", label: "One group per task" },
  { value: "none", label: "Don't group" },
]

const idleOptions = [
  { value: "10", label: "After 10 minutes" },
  { value: "30", label: "After 30 minutes" },
  { value: "60", label: "After 1 hour" },
  { value: "0", label: "Never" },
]

/** A dropdown of labelled values, as the desktop app's settings use. */
function Choice<T extends string>(props: { options: { value: T; label: string }[]; value: T; onChange: (value: T) => void }) {
  return (
    <Select
      options={props.options}
      current={props.options.find((option) => option.value === props.value)}
      value={(option) => option.value}
      label={(option) => option.label}
      placement="bottom-end"
      gutter={6}
      onSelect={(option) => option && props.onChange(option.value)}
    />
  )
}

/** A titled group of settings: the title above, the rows in a card under it with a hairline between them. */
function Section(props: { title: string; children: JSX.Element }) {
  return (
    <section class="settings-section">
      <h2 class="settings-section-title">{props.title}</h2>
      <div class="settings-list">{props.children}</div>
    </section>
  )
}

/**
 * A setting on one line: what it is (and a sentence on it) on the left, the control on the right; a narrow page stacks
 * them. `fixedBy` names the relay's environment variable when it fixes the setting.
 */
function Row(props: { label: string; description?: string; fixedBy?: string; children: JSX.Element }) {
  return (
    <div class="row">
      <div class="row-text">
        <span class="row-label">{props.label}</span>
        <Show when={props.description}>
          {(description) => (
            <span class="row-desc">
              <Rich text={description()} />
            </span>
          )}
        </Show>
      </div>
      <div class="row-control">
        {/* A setting the relay's environment fixes: the control shows the value in effect, disabled, and this says why. */}
        <Show when={props.fixedBy}>
          {(variable) => (
            <Tooltip
              placement="top"
              value={
                <>
                  Set by <code>{variable()}</code> on the relay. Unset it there to change this here.
                </>
              }
            >
              <span class="row-fixed" tabIndex={0} aria-label={`Set by ${variable()} on the relay`}>
                <Icon name="info" />
              </span>
            </Tooltip>
          )}
        </Show>
        {props.children}
      </div>
    </div>
  )
}
/** The connection in a few words, for the top of the card; Advanced has the long version. */
function statusText(state: AgentRelayState | undefined) {
  if (state === undefined) return "Connecting to the relay…"
  const remote = state.relay.remote ? state.relay.address : undefined
  switch (state.status) {
    case "connected":
      return remote ? `Connected to the relay at ${remote}` : "Connected to the relay on this computer"
    case "connecting":
      return "Connecting to the relay…"
    case "conflict":
      return "Another browser is using the relay"
    case "incompatible":
      return "This extension and the relay don't match"
    case "unpaired":
      return "Not paired with the relay"
    case "untrusted":
      return "The relay didn't accept this browser"
    default:
      return remote ? `Waiting for the relay at ${remote}` : "Waiting for an agent"
  }
}

/** The line under the status: where this browser stands, or the one thing to do next. Text in backticks shows as code. */
function statusDetail(state: AgentRelayState | undefined) {
  if (state === undefined) return undefined
  const remote = state.relay.remote ? state.relay.address : undefined
  switch (state.status) {
    case "connected":
      return state.browser ? `\`${state.browser.id}\` is how agents call this browser.` : "No agent is using a tab yet."
    case "offline":
      return remote
        ? "It starts the first time an agent there uses the browse tools."
        : "The relay starts the first time an agent uses the browse tools."
    case "conflict":
      return "Close browse in the other browser or profile, then reconnect."
    case "incompatible":
      return "Update this extension and the browse CLI on this computer."
    case "unpaired":
      return "Until it's paired, no agent can use this browser."
    case "untrusted":
      return "Enter a new code from `browse pair` on the relay's computer."
    default:
      return undefined
  }
}

/** The one action the state calls for, if any. */
const primaryAction = (state: AgentRelayState | undefined) =>
  state?.status === "unpaired" || state?.status === "untrusted" ? "pair" : state?.status === "conflict" || state?.status === "incompatible" ? "reconnect" : undefined

/** The relay's update state, in a sentence or two. */
function updateFacts(autoUpdate: NonNullable<AgentRelayState["autoUpdate"]>) {
  return [
    autoUpdate.version ? `Installed: ${autoUpdate.version}${autoUpdate.channel === "dev" ? " (dev channel)" : ""}.` : "",
    autoUpdate.pending ? `${autoUpdate.pending} is ready and switches in once no agent is using the browser.` : "",
    !autoUpdate.pending && autoUpdate.latest && autoUpdate.latest !== autoUpdate.version ? `Newest: ${autoUpdate.latest}.` : "",
    autoUpdate.checkFailed ? `Last update check failed: ${autoUpdate.checkFailed.replace(/[.!?]+$/, "")}.` : "",
  ]
    .filter(Boolean)
    .join(" ")
}

applyColorScheme()
render(() => <Settings />, document.getElementById("root")!)
