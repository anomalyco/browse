// Deterministic loopback fixture site for the perf harness: one server on 127.0.0.1, every response `no-store`, no
// external hosts (Chrome maps every other name to NOTFOUND). Routes: /perf/simple, /perf/complex, /perf/network.
import http from "node:http"
import type { AddressInfo } from "node:net"

const page = (title: string, body: string) =>
  `<!doctype html><html><head><meta charset="utf-8"><title>${title}</title><link rel="icon" href="data:,"></head><body>${body}</body></html>`

const go = `document.getElementById('out').textContent='clicked '+document.getElementById('q').value`

const simple = page("simple", `<h1>Simple</h1><p>Hello fixture.</p>
<label for=q>Query</label><input id=q name=q placeholder="type here">
<button id=go onclick="${go}">Go</button><a href="/perf/simple?next=1">Next</a><div id=out></div>`)

/** ≈2,000 elements: 200 table rows with an input, a button and a link each, plus a 50-link nav. */
function complex(): string {
  let rows = ""
  for (let i = 0; i < 200; i++) {
    rows += `<tr><td>${i}</td><td><span>Item number ${i}</span></td><td><input aria-label="qty ${i}" value="${i % 7}"></td><td><button onclick="this.textContent='ok ${i}'">Buy ${i}</button> <a href="#r${i}">link ${i}</a></td></tr>`
  }
  let nav = ""
  for (let i = 0; i < 50; i++) nav += `<li><a href="#s${i}">Section ${i}</a></li>`
  return page("complex", `<header><nav><ul>${nav}</ul></nav></header><main><h1>Complex</h1><label for=q>Search</label><input id=q><button id=go onclick="${go}">Go</button><div id=out></div><table><tbody>${rows}</tbody></table></main>`)
}

/** An app shell whose 20 items arrive from a fetch started 5 ms after load that takes 150 ms (late content). */
const network = page("network", `<nav><a href="/perf/simple">Home</a></nav><main id=app></main>
<script>addEventListener('load',()=>setTimeout(async()=>{const r=await fetch('/perf/api?ms=150');await r.json();document.getElementById('app').innerHTML=Array.from({length:20},(_,i)=>'<button>Item '+i+'</button>').join('')},5))</script>`)

export type Fixtures = { port: number; url: (path: string) => string; close: () => Promise<void> }

export async function startFixtures(): Promise<Fixtures> {
  const complexPage = complex()
  const server = http.createServer((request, response) => {
    const url = new URL(request.url ?? "/", "http://127.0.0.1")
    const send = (body: string, type = "text/html; charset=utf-8", status = 200) => {
      response.writeHead(status, { "content-type": type, "cache-control": "no-store" })
      response.end(body)
    }
    switch (url.pathname) {
      case "/perf/simple": return send(simple)
      case "/perf/complex": return send(complexPage)
      case "/perf/network": return send(network)
      case "/perf/api": {
        const ms = Math.min(Number(url.searchParams.get("ms") ?? 0), 5_000)
        setTimeout(() => send('{"ok":1}', "application/json"), ms)
        return
      }
    }
    send(page("not found", "<h1>404</h1>"), "text/html; charset=utf-8", 404)
  })
  await new Promise<void>((resolve, reject) => {
    server.once("error", reject)
    server.listen(0, "127.0.0.1", resolve)
  })
  const port = (server.address() as AddressInfo).port
  return {
    port,
    url: (p) => `http://127.0.0.1:${port}${p}`,
    close: () => new Promise((resolve) => { server.closeAllConnections(); server.close(() => resolve()) }),
  }
}
