#!/usr/bin/env node
// Run from the repository root with a local PRISMA source tree.
const assert = require('node:assert/strict')
const { execFileSync, spawn } = require('node:child_process')
const { X509Certificate, createHash, randomUUID } = require('node:crypto')
const { once } = require('node:events')
const { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } = require('node:fs')
const { createServer } = require('node:http')
const { request: httpsRequest } = require('node:https')
const { tmpdir } = require('node:os')
const { dirname, join, resolve } = require('node:path')
const { setTimeout: delay } = require('node:timers/promises')
const { chromium, webkit } = require('playwright')
const clientSource = require('./prisma/client.cjs')
const playback = require('./prisma/playback.cjs')
const checkSettings = require('./prisma/settings.cjs')
const checkPanel = require('./prisma/panel.cjs')
const checkServerSettings = require('./prisma/server-settings.cjs')

const checkout = resolve(process.argv[2] || '.')
const useLan = process.argv.includes('--lan')
const testHevc = process.argv.includes('--hevc')
const release = resolve(process.env.CARGO_TARGET_DIR || 'target', 'release')
const executable = process.env.CRAB_TEST_BIN ? resolve(process.env.CRAB_TEST_BIN) : join(release, 'crabserver')
const companion = join(dirname(executable), 'crabserver-gst')
const gstWorker = process.env.CRAB_TEST_GST_WORKER || (existsSync(companion) ? companion : null)
const userAgent =
  'Mozilla/5.0 (Linux; Android 13; Android TV Build/ABC; wv) AppleWebKit/537.36 Version/4.0 Chrome/145.0.0.0 Mobile Safari/537.36'

function makeMedia(dir) {
  function encode(name, args) {
    const file = join(dir, name)
    execFileSync('ffmpeg', ['-nostdin', '-v', 'error', ...args, file], { stdio: 'inherit' })
    return file
  }

  const subs = join(dir, 'subtitles.srt')
  writeFileSync(
    subs,
    '1\n00:00:00,000 --> 00:00:05,000\nНачало\n\n2\n00:00:44,000 --> 00:00:52,000\nПроверка перемотки\n',
  )
  const inputs = [
    '-f',
    'lavfi',
    '-i',
    'testsrc2=size=1280x720:rate=25',
    '-f',
    'lavfi',
    '-i',
    'sine=frequency=440:sample_rate=48000',
  ]
  const direct = encode('Тест PRISMA.webm', [
    ...inputs,
    '-t',
    '25',
    '-c:v',
    'libvpx-vp9',
    '-deadline',
    'realtime',
    '-cpu-used',
    '8',
    '-row-mt',
    '1',
    '-threads',
    '4',
    '-b:v',
    '2M',
    '-g',
    '50',
    '-c:a',
    'libopus',
  ])
  const multi = encode('Проверка AC3.mkv', [
    ...inputs,
    '-f',
    'lavfi',
    '-i',
    'sine=frequency=880:sample_rate=48000',
    '-i',
    subs,
    '-t',
    '72',
    '-map',
    '0:v',
    '-map',
    '1:a',
    '-map',
    '2:a',
    '-map',
    '3:s',
    '-c:v',
    'libx264',
    '-preset',
    'ultrafast',
    '-g',
    '50',
    '-b:v',
    '4500k',
    '-c:a:0',
    'ac3',
    '-b:a:0',
    '192k',
    '-metadata:s:a:0',
    'language=rus',
    '-metadata:s:a:0',
    'title=Русская AC3',
    '-c:a:1',
    'aac',
    '-metadata:s:a:1',
    'language=eng',
    '-metadata:s:a:1',
    'title=English AAC',
    '-c:s',
    'srt',
    '-metadata:s:s:0',
    'language=rus',
  ])
  let hdr
  if (gstWorker && execFileSync('ffmpeg', ['-hide_banner', '-encoders']).includes(' libx265 ')) {
    hdr = encode('Проверка HDR.mp4', [
      ...inputs,
      '-t',
      '25',
      '-vf',
      'format=yuv420p10le,setparams=range=limited:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc',
      '-c:v',
      'libx265',
      '-preset',
      'ultrafast',
      '-x265-params',
      'colorprim=9:transfer=16:colormatrix=9:pools=3:frame-threads=2:log-level=error:keyint=50',
      '-tag:v',
      'hvc1',
      '-movflags',
      '+faststart',
      '-ac',
      '6',
      '-c:a',
      'ac3',
      '-b:a',
      '448k',
    ])
  }
  return { direct, multi, hdr }
}

function makeUhd(dir) {
  const file = join(dir, 'Проверка 4K HDR.mkv')
  const subs = join(dir, 'subtitles.srt')
  writeFileSync(subs, '1\n00:00:44,000 --> 00:00:52,000\nПроверка перемотки\n')
  const source = 'testsrc2=size=3840x2160:rate=24,format=yuv420p10le'
  const color = 'setparams=range=limited:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc'
  const args = [
    '-nostdin',
    '-v',
    'error',
    '-f',
    'lavfi',
    '-i',
    source + ',' + color,
    '-f',
    'lavfi',
    '-i',
    'sine=frequency=440:sample_rate=48000',
    '-f',
    'lavfi',
    '-i',
    'sine=frequency=880:sample_rate=48000',
    '-i',
    subs,
    '-t',
    '54',
    '-map',
    '0:v',
  ]
  for (let index = 0; index < 9; index++) {
    args.push('-map', index % 2 ? '2:a' : '1:a')
  }
  args.push(
    '-map',
    '3:s',
    '-c:v',
    'libx265',
    '-preset',
    'ultrafast',
    '-crf',
    '23',
    '-x265-params',
    'colorprim=9:transfer=16:colormatrix=9:pools=3:frame-threads=2:' +
      'log-level=error:keyint=90:min-keyint=90:no-scenecut=1',
    '-c:a',
    'ac3',
    '-c:a:1',
    'eac3',
    '-ac',
    '6',
    '-b:a',
    '448k',
    '-c:s',
    'srt',
    file,
  )
  execFileSync('ffmpeg', args, { stdio: 'inherit' })
  return file
}

function start(binary, args) {
  const env = { ...process.env, NO_COLOR: '1', RUST_LOG: 'crabserver=info' }
  for (const key of Object.keys(env)) {
    if (key.startsWith('CRAB_')) delete env[key]
  }
  // The GStreamer path must also work without ffmpeg or ffprobe in PATH.
  if (args.includes('--gst')) env.PATH = '/usr/bin:/bin'
  const proc = spawn(binary, args, { env, stdio: ['ignore', 'pipe', 'inherit'] })
  proc.stdout.setEncoding('utf8')
  let log = ''
  proc.stdout.on('data', chunk => {
    log = (log + chunk).slice(-4096)
  })
  let error
  proc.on('error', value => {
    error = value
  })
  return {
    async waitFor(pattern) {
      for (let attempt = 0; attempt < 300; attempt++) {
        if (error) throw error
        const match = pattern.exec(log)
        if (match) return match[0]
        if (proc.exitCode !== null) break
        await delay(50)
      }
      throw new Error('Failed to start ' + binary + '\n' + log)
    },
    async stop(signal = 'SIGTERM') {
      if (error || proc.exitCode !== null || proc.signalCode) return
      const stopped = once(proc, 'exit')
      const timer = setTimeout(() => proc.kill('SIGKILL'), 10000)
      proc.kill(signal)
      try {
        const [code] = await stopped
        assert.equal(code, 0, 'Unclean shutdown of ' + binary)
      } finally {
        clearTimeout(timer)
      }
    },
  }
}

function clientAsset(path) {
  if (path === '/') {
    return { contentType: 'text/html', body: '<meta charset="utf-8">' }
  }
  if (/^\/vender\/torrent-mse\/1\/[\w./-]+\.(js|wasm)$/.test(path) && !path.includes('..')) {
    try {
      const body = readFileSync(join(checkout, 'public', path))
      const contentType = path.endsWith('.js') ? 'text/javascript' : 'application/wasm'
      return { body, contentType }
    } catch {
      // Fall through for a missing asset.
    }
  }
  return { status: 404, body: '', contentType: 'text/plain' }
}

async function serveClient() {
  // HTTP workers need a real origin. This fixture only serves local assets
  // and never forwards requests to the public site.
  const assets = createServer((request, response) => {
    const asset = clientAsset(new URL(request.url, 'http://prisma.ws').pathname)
    response.writeHead(asset.status || 200, { 'Content-Type': asset.contentType })
    response.end(asset.body)
  })
  assets.listen(0, '127.0.0.1')
  await once(assets, 'listening')
  return assets
}

async function tlsPort() {
  const socket = createServer()
  socket.listen(0, '127.0.0.1')
  await once(socket, 'listening')
  const port = socket.address().port
  await new Promise(resolve => socket.close(resolve))
  return String(port)
}

// The shared port accepts settings changes only on the HTTPS admin side.
async function enableHistory(base, data, headers) {
  const certificate = new X509Certificate(readFileSync(join(data, 'crabserver.pem')))
  const url = new URL('/settings', base)
  url.protocol = 'https:'
  const request = httpsRequest(url, {
    method: 'POST',
    ca: certificate.toString(),
    headers: { ...headers, 'Content-Type': 'application/json' },
  })
  const response = once(request, 'response')
  request.end(JSON.stringify({ action: 'set', sets: { TrackTimecode: true } }))
  const [result] = await response
  result.resume()
  assert.equal(result.statusCode, 200)
}

async function probePlayerStream(origin, link) {
  // A native player may inspect the stream with a different HTTP client
  // before its decoder sends the first Range request.
  const target = new URL(link)
  assert.equal(target.origin, origin)
  assert.match(target.pathname, /^\/stream(?:\/|$)/)
  assert.equal(target.username, '')
  assert.equal(target.password, '')
  const response = await fetch(target, {
    headers: { 'User-Agent': 'ViMu/test' },
    redirect: 'error',
    signal: AbortSignal.timeout(15000),
  })
  try {
    assert.equal(response.status, 200, 'Unauthenticated native probe failed')
  } finally {
    await response.body?.cancel()
  }
}

async function run(assets, dir, file, mode, options = {}) {
  const { authenticated = false, tls = false, native = null, hdr = false, uhd = false } = options
  const shared = Boolean(options.shared)
  const data = mkdtempSync(join(dir, 'data-'))
  const auth = authenticated ? randomUUID() : null
  const headers = {}
  if (auth) {
    writeFileSync(join(data, 'accs.db'), JSON.stringify({ player: auth }), { mode: 0o600 })
    headers.Authorization = 'Basic ' + Buffer.from('player:' + auth).toString('base64')
  }
  const seed = start(join(release, 'examples/local_seed'), [file, '--piece-kib', uhd ? '2048' : '256'])
  let server
  let browser
  try {
    const info = JSON.parse(await seed.waitFor(/^\{.*"magnet":.*\}$/m))
    const args = [
      '--offline',
      '--peer',
      info.peer,
      '--path',
      data,
      '--port',
      '0',
      '--memory-mib',
      uhd ? '64' : '4',
    ]
    if (useLan && !shared) args.push('--lan')
    else args.push('--ip', '127.0.0.1')
    if (!shared) {
      args.push('--prisma', '--player-origin', tls ? 'https://prisma.ws' : 'http://prisma.ws')
    }
    if (auth) args.push('--httpauth')
    if (native) args.push('--gst', '--gst-worker', gstWorker)
    else if (mode === 'hls') args.push('--hls')
    const securePort = tls || shared ? await tlsPort() : null
    if (securePort) args.push('--ssl', '--sslport', securePort)
    if (shared) args.push('--http-players', '127.0.0.1', '--public-url', 'https://127.0.0.1:' + securePort)
    server = start(executable, args)
    const listener = await server.waitFor(/https?:\/\/127\.0\.0\.1:\d+/)
    const base = shared ? listener.replace('https:', 'http:') : listener
    if (shared) await enableHistory(base, data, headers)
    const version = async () => {
      const response = await fetch(base + '/version', { headers })
      assert.equal(response.status, 200)
      return response.json()
    }
    const settings = await version()
    if (mode === 'hls') {
      const probe = await fetch(base + '/gst/echo', { headers })
      const status = await probe.json()
      assert.equal(status.engine, native ? 'gstreamer' : 'ffmpeg')
      if (hdr) {
        assert.equal(status.hdr_tone_mapping.works, true)
        const change = await fetch(base + '/gst/settings', {
          method: 'POST',
          headers: { ...headers, Origin: base, 'Content-Type': 'application/json' },
          body: JSON.stringify({ action: 'set', config: { HDRToSDR: true, TranscodeH265: false } }),
        })
        assert.equal(change.status, 200)
      }
    }
    const url = new URL(base)
    if (useLan && !shared) {
      assert(settings.addresses[1], 'A private IPv4 address is required for --lan')
      url.hostname = settings.addresses[1]
    }
    const rules = 'MAP prisma.ws 127.0.0.1:' + assets.address().port + ', EXCLUDE ' + url.hostname + ', MAP * ~NOTFOUND'
    const flags = ['--host-resolver-rules=' + rules]
    // A system proxy can take precedence over Chromium's name mapping.
    // Point this browser at the fixture and keep the server connection direct.
    const proxy = {
      server: 'http://127.0.0.1:' + assets.address().port,
      bypass: ['127.0.0.1', url.hostname].join(','),
    }
    if (tls) {
      // Only accept the ephemeral server key in this disposable browser.
      const cert = new X509Certificate(readFileSync(join(data, 'crabserver.pem')))
      const spki = cert.publicKey.export({ type: 'spki', format: 'der' })
      flags.push('--ignore-certificate-errors-spki-list=' + createHash('sha256').update(spki).digest('base64'))
      url.protocol = 'https:'
      url.port = securePort
    }
    browser = uhd ? await webkit.launch() : await chromium.launch({ args: flags, proxy })
    const page = await browser.newPage({ userAgent })
    if (shared) {
      await page.exposeFunction('probePlayerStream', link => probePlayerStream(url.origin, link))
    }
    const errors = []
    const masters = []
    const toneMaps = []
    page.on('response', response => {
      if (new URL(response.url()).pathname.endsWith('/master.m3u8')) {
        masters.push(response.headers()['x-crabserver-video'])
        toneMaps.push(response.headers()['x-crabserver-tone-map'])
      }
    })
    page.on('pageerror', error => errors.push(error.message))
    if (uhd) {
      // Use WebKit's system HEVC decoder on macOS and serve PRISMA locally.
      await page.route('**/*', route => {
        const request = new URL(route.request().url())
        if (request.protocol === 'blob:' || request.origin === url.origin) return route.continue()
        if (request.origin === 'http://prisma.ws') return route.fulfill(clientAsset(request.pathname))
        return route.abort()
      })
    }
    if (tls) {
      await page.context().grantPermissions(['local-network-access'], { origin: 'https://prisma.ws' })
      await page.route('https://prisma.ws/**', route =>
        route.fulfill(clientAsset(new URL(route.request().url()).pathname)),
      )
    }
    const document = await page.goto(url.protocol + '//prisma.ws/')
    assert.equal(await document.text(), clientAsset('/').body, 'Expected the local PRISMA fixture')
    await page.addScriptTag({ path: join(checkout, 'public/vender/jquery/jquery.js') })
    if (mode === 'hls') await page.addScriptTag({ path: join(checkout, 'public/vender/hls/hls.js') })
    await page.addScriptTag({ content: clientSource(checkout, url.origin, auth) })
    const result = await page.evaluate(playback, { magnet: info.magnet, mode, auth, uhd, shared })
    if (native) {
      assert(masters.length > 0)
      for (const value of masters) assert.match(value, native)
      for (const value of toneMaps) assert.equal(value, hdr ? 'pq-to-bt709' : undefined)
    }
    if (result.ends) {
      const expected = readFileSync(file)
      assert.deepEqual(Buffer.from(result.ends[0]), expected.subarray(0, 4096))
      assert.deepEqual(Buffer.from(result.ends[1]), expected.subarray(-4096))
    }
    assert.equal((await version()).reserved_bytes, 0)
    if (!shared && (masters[0] === 'copy-h264' || uhd)) {
      await checkPanel(page, base, info.magnet, uhd)
      await checkServerSettings(page, base)
      await checkSettings(page, base)
    }
    assert.deepEqual(errors, [])
    const engine = [masters[0] || mode, toneMaps[0]].filter(Boolean).join(' ')
    console.log('OK', engine, auth ? 'Basic' : 'anonymous', shared ? 'HTTP + TLS' : url.origin, 'position', result.time.toFixed(2))
  } finally {
    try {
      await browser?.close()
    } finally {
      await Promise.all([server?.stop(), seed.stop('SIGINT')])
    }
  }
}

async function main() {
  if (!process.argv[2]) throw new Error('Usage: node scripts/check_prisma.cjs <PRISMA checkout> [--lan] [--hevc]')
  clientSource(checkout, 'http://127.0.0.1', null)
  const build = ['build', '--locked', '--release', '--example', 'local_seed']
  if (!process.env.CRAB_TEST_BIN) build.push('--bin', 'crabserver')
  execFileSync('cargo', build, { stdio: 'inherit' })
  const dir = mkdtempSync(join(tmpdir(), 'crabserver-prisma-'))
  let assets
  try {
    assets = await serveClient()
    if (testHevc) {
      assert(gstWorker, 'The HEVC test requires crabserver-gst')
      await run(assets, dir, makeUhd(dir), 'hls', { native: /^copy-h265$/, uhd: true })
      return
    }
    const files = makeMedia(dir)
    const encoders = /^(videotoolbox|x264|nvenc|qsv|amf|vaapi|media-foundation|d3d12)$/
    await run(assets, dir, files.multi, 'wasm', { authenticated: true, shared: true })
    await run(assets, dir, files.direct, 'direct')
    await run(assets, dir, files.multi, 'wasm')
    await run(assets, dir, files.multi, 'wasm', { authenticated: true })
    await run(assets, dir, files.multi, 'wasm', { authenticated: true, tls: true })
    await run(assets, dir, files.direct, 'hls')
    if (gstWorker) {
      await run(assets, dir, files.multi, 'hls', { native: /^copy-h264$/, authenticated: true, shared: true })
      await run(assets, dir, files.multi, 'hls', { native: /^copy-h264$/ })
      await run(assets, dir, files.direct, 'hls', { native: encoders })
      if (files.hdr) await run(assets, dir, files.hdr, 'hls', { native: encoders, hdr: true })
    }
  } finally {
    assets?.close()
    rmSync(dir, { recursive: true, force: true })
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
