// Navigator, Intl, graphics and hardware values, run identically in the window and in dedicated, shared and service
// workers by the stealth probe (probe.html). A real browser reports consistent values everywhere; spoofing often
// misses worker scopes or Client Hints.
self.__probeSnapshot = async function () {
  const nav = self.navigator
  const isWindow = typeof document !== "undefined" && typeof window !== "undefined"

  const fnv1a = (bytes) => {
    let hash = 0x811c9dc5
    for (let i = 0; i < bytes.length; i++) {
      hash ^= bytes[i]
      hash = Math.imul(hash, 0x01000193) >>> 0
    }
    return hash.toString(16).padStart(8, "0")
  }

  let highEntropy = null
  try {
    highEntropy = nav.userAgentData
      ? await nav.userAgentData.getHighEntropyValues([
          "architecture",
          "bitness",
          "model",
          "platformVersion",
          "fullVersionList",
          "uaFullVersion",
        ])
      : null
  } catch (error) {
    highEntropy = { error: String(error) }
  }

  let intl = null
  try {
    const dt = Intl.DateTimeFormat().resolvedOptions()
    const nf = Intl.NumberFormat().resolvedOptions()
    intl = {
      locale: dt.locale,
      calendar: dt.calendar,
      numberingSystem: dt.numberingSystem,
      timeZone: dt.timeZone,
      hourCycle: dt.hourCycle ?? null,
      numberLocale: nf.locale,
      numberSystem: nf.numberingSystem,
    }
  } catch (error) {
    intl = { error: String(error) }
  }

  let canvasHash = null
  try {
    let canvas = null
    if (typeof OffscreenCanvas !== "undefined") {
      canvas = new OffscreenCanvas(180, 40)
    } else if (isWindow) {
      canvas = document.createElement("canvas")
      canvas.width = 180
      canvas.height = 40
    }
    if (canvas) {
      const ctx = canvas.getContext("2d")
      if (ctx) {
        ctx.fillStyle = "#f0f4f8"
        ctx.fillRect(0, 0, 180, 40)
        ctx.fillStyle = "#1a365d"
        ctx.fillRect(10, 8, 90, 24)
        ctx.strokeStyle = "#e53e3e"
        ctx.lineWidth = 3
        ctx.beginPath()
        ctx.arc(150, 20, 10, 0, Math.PI * 1.5)
        ctx.stroke()
        const data = ctx.getImageData(0, 0, 180, 40).data
        canvasHash = fnv1a(data)
      }
    }
  } catch (error) {
    canvasHash = `error:${String(error)}`
  }

  let webgl = null
  try {
    let canvas = null
    if (typeof OffscreenCanvas !== "undefined") {
      canvas = new OffscreenCanvas(16, 16)
    } else if (isWindow) {
      canvas = document.createElement("canvas")
      canvas.width = 16
      canvas.height = 16
    }
    if (canvas) {
      const gl = canvas.getContext("webgl")
      if (gl) {
        const info = gl.getExtension("WEBGL_debug_renderer_info")
        webgl = {
          vendor: info ? gl.getParameter(info.UNMASKED_VENDOR_WEBGL) : gl.getParameter(gl.VENDOR),
          renderer: info ? gl.getParameter(info.UNMASKED_RENDERER_WEBGL) : gl.getParameter(gl.RENDERER),
          version: gl.getParameter(gl.VERSION),
        }
      }
    }
  } catch (error) {
    webgl = { error: String(error) }
  }

  let webgpu = null
  try {
    if (nav.gpu && typeof nav.gpu.requestAdapter === "function") {
      const adapter = await nav.gpu.requestAdapter()
      if (adapter) {
        const info = adapter.info ?? (typeof adapter.requestAdapterInfo === "function" ? await adapter.requestAdapterInfo() : null)
        webgpu = info
          ? {
              vendor: info.vendor ?? null,
              architecture: info.architecture ?? null,
              device: info.device ?? null,
              description: info.description ?? null,
            }
          : { available: true }
      } else {
        webgpu = { adapter: null }
      }
    } else {
      webgpu = { unavailable: true }
    }
  } catch (error) {
    webgpu = { error: String(error) }
  }

  let audio = { unavailable: true }
  if (isWindow && typeof OfflineAudioContext !== "undefined") {
    try {
      const ctx = new OfflineAudioContext(1, 512, 44100)
      const osc = ctx.createOscillator()
      osc.type = "triangle"
      osc.frequency.value = 1000
      const comp = ctx.createDynamicsCompressor()
      osc.connect(comp)
      comp.connect(ctx.destination)
      osc.start(0)
      const buf = await ctx.startRendering()
      const samples = buf.getChannelData(0)
      let sum = 0
      for (let i = 0; i < samples.length; i++) sum += Math.abs(samples[i])
      audio = { sum: +sum.toFixed(6), sampleRate: ctx.sampleRate }
    } catch (error) {
      audio = { error: String(error) }
    }
  }

  let fonts = { unavailable: true }
  if (isWindow) {
    try {
      const canvas = document.createElement("canvas")
      const ctx = canvas.getContext("2d")
      const families = ["monospace", "sans-serif", "serif", "Arial", "Helvetica", "Times New Roman", "Courier New"]
      const widths = {}
      if (ctx) {
        for (const family of families) {
          ctx.font = `16px "${family}", monospace`
          widths[family] = +ctx.measureText("mmmmmmmmmmlli").width.toFixed(2)
        }
      }
      fonts = { widths }
    } catch (error) {
      fonts = { error: String(error) }
    }
  }

  return {
    userAgent: nav.userAgent,
    uaBrands: nav.userAgentData ? nav.userAgentData.brands.map((brand) => `${brand.brand}/${brand.version}`).join(", ") : null,
    uaPlatform: nav.userAgentData ? nav.userAgentData.platform : null,
    uaMobile: nav.userAgentData ? nav.userAgentData.mobile : null,
    highEntropy,
    platform: nav.platform,
    hardwareConcurrency: nav.hardwareConcurrency,
    deviceMemory: nav.deviceMemory ?? null,
    languages: nav.languages ? Array.from(nav.languages).join(",") : null,
    language: nav.language,
    timezone: Intl.DateTimeFormat().resolvedOptions().timeZone,
    timezoneOffset: new Date().getTimezoneOffset(),
    intl,
    canvasHash,
    webgl,
    webgpu,
    audio,
    fonts,
    webdriver: nav.webdriver ?? null,
  }
}
