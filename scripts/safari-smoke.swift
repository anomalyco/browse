// Run from the repository root after staging dist-safari/extension.
import AppKit
import WebKit

let app = NSApplication.shared
app.setActivationPolicy(.prohibited)
guard app.activationPolicy() == .prohibited else { fail("could not prohibit activation") }
let resources = URL(fileURLWithPath: "dist-safari/extension", isDirectory: true)
let world = WKContentWorld.world(name: "browse.smoke")
let config = WKWebViewConfiguration()
config.websiteDataStore = .nonPersistent()

func fail(_ message: String) -> Never {
    FileHandle.standardError.write(Data("Safari smoke: \(message)\n".utf8))
    exit(1)
}

func inject(_ js: String) {
    config.userContentController.addUserScript(WKUserScript(
        source: js, injectionTime: .atDocumentStart, forMainFrameOnly: true, in: world))
}

// Model just the message port. Exercise the actual installed dispatcher in WebKit.
inject("""
globalThis.browser = { runtime: { id: 'smoke', onMessage: {
    addListener(listener) { globalThis.receive = listener }
} } }
""")
for file in ["helpers-bundle.js", "content-bundle.js"] {
    inject(try String(contentsOf: resources.appendingPathComponent(file), encoding: .utf8))
}

let check = """
async function rpc(action, payload = {}) {
    const reply = await receive({ __bfx: true, action, payload }, { id: 'smoke' })
    if (!reply?.ok || !reply.docToken) throw Error(action + ': ' + JSON.stringify(reply?.error))
    return reply.result
}
const { token: receiverToken } = await rpc('installHelpers')
if (!(await rpc('installInjected', { receiverToken, frameSeq: 1 })).value) throw Error('installInjected')
const { value } = await rpc('callHelper', { receiverToken, method: 'capture',
    specJson: JSON.stringify([{ v: { maxItems: 20, maxCandidates: 100, depth: 10 } }]) })
if (!value.entries.some(e => e.role === 'button' && e.name === 'Send')) throw Error('missing snapshot button')
const packaged = async (name, ...args) => (await rpc('packaged', { name, args, awaitPromise: true })).value
if ((await packaged('tab-info'))[1] !== 'Inbox') throw Error('title')
if (!(await packaged('labels', 5)).labels.some(l => l.text === 'Send')) throw Error('labels')
if (!await packaged('handoff-install', 'h', 'Review', Date.now() + 5000)) throw Error('handoff')
await packaged('handoff-remove', 'h')
await packaged('demonstrate-install', 'd')
const field = document.querySelector('input')
field.focus()
await rpc('insertText', { text: 'hello' })
if (field.value !== 'hello') throw Error('insertText')
const rect = document.querySelector('button').getBoundingClientRect()
for (const kind of ['down', 'up']) {
    await rpc('pointer', { kind, x: rect.x + rect.width / 2, y: rect.y + rect.height / 2, button: 'left' })
}
if (document.title !== 'Sent hello') throw Error('click')
await packaged('demonstrate-remove', 'd')
return true
"""

final class Smoke: NSObject, WKNavigationDelegate {
    func webView(_ view: WKWebView, didFail navigation: WKNavigation!, withError error: Error) {
        fail("navigation: \(error)")
    }
    func webView(_ view: WKWebView, didFailProvisionalNavigation navigation: WKNavigation!, withError error: Error) {
        fail("provisional navigation: \(error)")
    }
    func webView(_ view: WKWebView, didFinish navigation: WKNavigation!) {
        view.callAsyncJavaScript(check, arguments: [:], in: nil, in: world) { result in
            switch result {
            case .success(let value) where value as? Bool == true:
                print("WebKit: snapshot, packaged scripts, insertText and pointer click passed")
                exit(0)
            case .success: fail("missing result")
            case .failure(let error): fail("\(error as NSError)")
            }
        }
    }
}

let delegate = Smoke()
let view = WKWebView(frame: CGRect(x: 0, y: 0, width: 800, height: 600), configuration: config)
view.navigationDelegate = delegate
DispatchQueue.main.asyncAfter(deadline: .now() + 20) { fail("20 second timeout") }
view.loadHTMLString("""
  <title>Inbox</title><input aria-label="Message">
  <button onclick="document.title = 'Sent ' + document.querySelector('input').value">Send</button>
  """, baseURL: nil)
app.run()
