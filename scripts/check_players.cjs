// Use a trusted local copy of Lampa's src/interaction/torserver.js and a
// video you own. No client assets or media are shipped with CrabServer.
'use strict'

const assert = require('node:assert/strict')
const { spawn } = require('node:child_process')
const { once } = require('node:events')
const { openSync, readSync, closeSync, readFileSync, writeFileSync } = require('node:fs')
const { join, resolve } = require('node:path')
const { createInterface } = require('node:readline')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

const [, , source, video] = process.argv
const uhd = process.argv.includes('--play-4k')
const authenticated = process.argv.includes('--auth')
if (!source || !video) {
  throw new Error('Usage: node scripts/check_players.cjs <torserver.js> <video> [--play-4k]')
}
if (uhd && !process.env.CRAB_TEST_GST_WORKER) {
  throw new Error('Set CRAB_TEST_GST_WORKER and use a 4K HEVC/AAC MP4 longer than 40 s')
}

function adapter(url) {
  const script = readFileSync(source, 'utf8')
    .replace(/^import .*$/gm, '')
    .replace('export default ', 'return ')
  // The actual adapter chooses actions, request bodies, response fields,
  // playback URLs and cache checks. Supply only the storage and HTTP layer.
  return [
    'window.player = (function() {',
    'const settings = ' + JSON.stringify({
      torrserver_url: url,
      torrserver_preload: true,
      torrserver_gts: true,
    }),
    'window.settings = settings',
    'const Storage = {get: k => settings[k], field: k => settings[k]}',
    'const Utils = {checkEmptyUrl: x => x}',
    'const Lang = {translate: text => text}',
    'class Request {',
    '  clear() {}',
    '  timeout() {}',
    '  errorDecode(error) { return String(error) }',
    '  silent(url, success, failure, data, options) {',
    '    const headers = {"X-Lampa-Origin": location.origin}',
    '    if (data) headers["Content-Type"] = "application/x-www-form-urlencoded; charset=UTF-8"',
    '    fetch(url, {method: data ? "POST" : "GET", headers, body: data})',
    '      .then(async res => {',
    '        if (!res.ok) throw new Error(url + " returned " + res.status)',
    '        return options?.dataType === "text" ? res.text() : res.json()',
    '      }).then(success, failure)',
    '  }',
    '}',
    script,
    '})()',
  ].join('\n')
}

async function newPlayer(browser, host, address) {
  const page = await browser.newPage()
  page.on('console', message => {
    if (message.type() === 'error') console.error(message.text())
  })
  const origin = (uhd ? 'http://' : 'https://') + host
  if (!uhd) await page.context().grantPermissions(['local-network-access'], { origin })
  await page.route('**/*', route => {
    const url = new URL(route.request().url())
    // Only the file picker supplies credentials. Native players receive
    // just the media URL, including for HLS playlists and Range retries.
    if (authenticated && url.origin === address) {
      const media = url.pathname.startsWith('/play/')
        || (url.pathname.startsWith('/stream') && url.searchParams.has('play'))
        || /^\/gst\/[^/]+\/(?!probe|heartbeat)/.test(url.pathname)
      if (!media) {
        const headers = route.request().headers()
        headers.authorization = 'Basic ' + Buffer.from('player:fixture-password').toString('base64')
        return route.continue({ headers })
      }
    }
    if (url.origin === address || url.protocol === 'blob:') return route.continue()
    if (url.origin === origin) return route.fulfill({ contentType: 'text/html', body: '<title>Player</title>' })
    return route.abort()
  })
  await page.goto(origin)
  page.setDefaultTimeout(15000)
  return page
}

async function matchBytes(page, url, start) {
  const data = await page.evaluate(async ({ url, start }) => {
    const response = await fetch(url, { headers: { Range: 'bytes=' + start + '-' + (start + 4095) } })
    if (response.status !== 206) throw new Error('Range response ' + response.status)
    return Array.from(new Uint8Array(await response.arrayBuffer()))
  }, { url, start })
  const fd = openSync(video, 'r')
  try {
    const expected = Buffer.alloc(4096)
    assert.equal(readSync(fd, expected, 0, expected.length, start), expected.length)
    assert.deepEqual(Buffer.from(data), expected)
  } finally {
    closeSync(fd)
  }
}

async function playUhd(page, url, hls) {
  if (hls) await page.addScriptTag({ path: resolve(__dirname, '../vendor/hls.js/hls.min.js') })
  const playback = await page.evaluate(async ({ url, hls }) => {
    const video = document.createElement('video')
    video.muted = true
    video.playsInline = true
    document.body.append(video)
    const start = performance.now()
    let player
    let failure
    let timer
    const frames = []
    const waitForFrame = async (target) => {
      const expected = performance.now() + 20000
      while (performance.now() < expected) {
        if (failure) throw new Error(failure)
        if (video.error) throw new Error('Video error ' + video.error.code + ' ' + video.error.message)
        if (!video.seeking && video.readyState >= 2 && video.currentTime > target + 0.25) {
          const time = video.currentTime
          if (time > target + 4) throw new Error('Unexpected seek position ' + time)
          const presented = await new Promise((resolve, reject) => {
            const deadline = setTimeout(() => reject(new Error('Missing video frame')), 5000)
            video.requestVideoFrameCallback((_, metadata) => {
              clearTimeout(deadline)
              resolve(metadata.mediaTime)
            })
          })
          if (presented < target || presented > target + 5) {
            throw new Error('Unexpected video frame time ' + presented)
          }
          frames.push([video.videoWidth, video.videoHeight, presented])
          return
        }
        await new Promise(resolve => setTimeout(resolve, 50))
      }
      throw new Error('Video stalled at ' + video.currentTime + ' while seeking to ' + target)
    }

    try {
      if (hls) {
        player = new Hls({ enableWorker: false, maxBufferLength: 8, maxMaxBufferLength: 8 })
        player.on(Hls.Events.ERROR, (_, error) => {
          if (error.fatal) failure = error.details
        })
        player.loadSource(url)
        player.attachMedia(video)
      } else {
        video.src = url
      }
      const timeout = new Promise((_, reject) => {
        timer = setTimeout(() => reject(new Error(failure || 'Play timeout')), 25000)
      })
      await Promise.race([video.play(), timeout])
      await waitForFrame(0)
      const startup = Math.round(performance.now() - start)
      for (const position of [36, 8]) {
        video.currentTime = position
        await waitForFrame(position)
      }
      return { startup, frames }
    } finally {
      clearTimeout(timer)
      video.pause()
      player?.destroy()
      video.removeAttribute('src')
      video.load()
      video.remove()
    }
  }, { url, hls })
  for (const [width, height] of playback.frames) {
    assert.equal(width, 3840)
    assert.equal(height, 2160)
  }
  console.log(hls ? 'Lampa HLS' : 'VoKino direct', 'WebKit 4K and seeks', playback)
}

async function lampa(browser, address, seed, gst) {
  const page = await newPlayer(browser, 'lampa.mx', address)
  await page.addScriptTag({ content: adapter(address) })
  const call = (action, ...args) => page.evaluate(({ action, args }) => {
    return new Promise((ok, fail) => window.player[action](...args, ok, fail))
  }, { action, args })
  const info = await call('connected')
  assert.ok(info.CacheSize)
  if (gst) await page.waitForFunction(() => window.player.gstWork())
  const added = await call('add', { link: seed.magnet, title: 'Local test' })
  assert.equal(added.hash, seed.hash)
  await page.waitForFunction(hash => new Promise(resolve => {
    let found = false
    window.player.files(hash, item => {
      found = item.file_stats?.[0]?.length > 0
    }, () => {})
    setTimeout(() => resolve(found), 150)
  }), seed.hash)
  const file = (await call('files', seed.hash)).file_stats[0]
  assert.equal(file.length, seed.bytes)
  assert.ok((await call('my')).some(item => item.hash === seed.hash))
  const stream = hls => page.evaluate(({ file, hash, hls }) => {
    window.settings.torrserver_gts = hls
    return window.player.stream(file.path, hash, file.id)
  }, { file, hash: seed.hash, hls })
  const direct = await stream(false)
  const playback = await page.evaluate(async url => {
    const response = await fetch(url)
    if (!response.ok) throw new Error('Lampa preload ' + response.status)
    return window.player.toPlayUrl(url)
  }, direct)
  await matchBytes(page, playback, 0)
  await matchBytes(page, playback, seed.bytes - 4096)
  assert.ok((await call('cache', seed.hash)).Filled > 0)
  await call('viewedSet', seed.hash, file.id, 12.5)
  assert.ok((await call('viewed', seed.hash)).some(item => item.file_index === file.id))
  if (gst) {
    const masterUrl = await stream(true)
    const result = await page.evaluate(async url => {
      async function load(path) {
        const response = await fetch(new URL(path, url))
        if (!response.ok) throw new Error('HLS ' + response.status + ' ' + path)
        return response
      }
      const media = text => text.split('\n').filter(line => line && !line.startsWith('#'))
      const response = await load(url)
      const master = await response.text()
      const playlist = await (await load(media(master)[0])).text()
      const parts = media(playlist)
      const buffer = await (await load(parts[0])).arrayBuffer()
      return {
        video: response.headers.get('x-crabserver-video'),
        bytes: buffer.byteLength,
        segments: parts.length,
      }
    }, masterUrl)
    assert.ok(result.bytes > 1024)
    console.log('Lampa GST', result)
    if (uhd) {
      assert.equal(result.video, 'copy-h265')
      await playUhd(page, masterUrl, true)
    }
    await page.evaluate(async url => {
      const response = await fetch(url)
      if (!response.ok) throw new Error('Unable to close session')
    }, address + '/gst/remove?hash=' + seed.hash)
  }
  await call('remove', seed.hash)
  await page.close()
  console.log('Lampa adapter, library, preload, Range, cache, history and remove OK')
}

async function vokino(browser, address, seed) {
  const page = await newPlayer(browser, 'web.vokino.pro', address)
  // Reproduce the web player's three-character API negotiation and
  // mixed-case old/new requests without using an account or a remote API.
  const urls = await page.evaluate(async ({ address, seed }) => {
    async function get(path, data) {
      const response = await fetch(address + path, data ? {
        method: 'POST',
        headers: { 'Content-Type': 'application/x-www-form-urlencoded; charset=UTF-8' },
        body: JSON.stringify(data),
      } : {})
      if (!response.ok) throw new Error(path + ' ' + response.status)
      return response
    }
    const version = await (await get('/echo')).text()
    if (!['Mat', 'SpA', '1.2'].includes(version.slice(0, 3))) throw new Error(version)
    const entry = await (await get('/torrents', {
      action: 'add',
      link: seed.magnet,
      Link: seed.magnet,
      title: 'Local test',
      poster: null,
      save_to_db: true,
      DontSave: false,
    })).json()
    const hash = entry.hash
    if (hash !== seed.hash) throw new Error('Hash mismatch')
    const view = async () => (await get('/torrents', { action: 'get', hash, Hash: hash })).json()
    const wait = async predicate => {
      for (let i = 0; i < 120; i++) {
        const item = await view()
        if (predicate(item)) return item
        await new Promise(resolve => setTimeout(resolve, 100))
      }
      throw new Error('Playback not ready')
    }
    const file = (await wait(item => item.file_stats?.length)).file_stats[0]
    const path = '/stream?link=' + hash + '&index=' + file.id
    await get(path + '&preload')
    await wait(item => item.stat === 3 || item.preloaded_bytes >= 0.9 * item.preload_size && item.preload_size > 0)
    const list = await (await get('/playlistall/all.m3u')).text()
    if (!list.includes(hash)) throw new Error('Missing M3U entry')
    return [address + path + '&play', address + '/play/' + hash + '/' + file.id]
  }, { address, seed })
  await matchBytes(page, urls[0], 1024)
  await matchBytes(page, urls[1], seed.bytes - 4096)
  if (uhd) await playUhd(page, urls[0], false)
  await page.close()
  console.log('VoKino web protocol, version, add, files, preload, M3U, direct and webOS Range OK')
}

async function main() {
  const seedPath = process.env.CRAB_TEST_SEED || resolve('target/debug/examples/local_seed')
  const seeder = spawn(seedPath, [video, '--piece-kib', uhd ? '2048' : '256'], {
    stdio: ['ignore', 'pipe', 'inherit'],
  })
  const reader = createInterface({ input: seeder.stdout })
  try {
    const [line] = await Promise.race([
      once(reader, 'line'),
      once(seeder, 'exit').then(() => { throw new Error('Seed failed to start') }),
    ])
    const info = JSON.parse(line)
    const args = ['--offline', '--lan', '--peer', info.peer, '--memory-mib', uhd ? '64' : '8']
    if (authenticated) args.push('--httpauth')
    const gst = process.env.CRAB_TEST_GST_WORKER
    if (gst) args.push('--gst', '--gst-worker', gst)
    const browser = uhd
      ? await webkit.launch()
      : await chromium.launch({ args: ['--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1'] })
    try {
      const prepare = directory => {
        if (authenticated) {
          writeFileSync(join(directory, 'accs.db'), JSON.stringify({ player: 'fixture-password' }), { mode: 0o600 })
        }
      }
      await withServer(args, async ({ address }) => {
        await lampa(browser, address, info, gst)
        await vokino(browser, address, info)
      }, { prepare })
    } finally {
      await browser.close()
    }
  } finally {
    reader.close()
    if (seeder.exitCode === null && seeder.signalCode === null) seeder.kill('SIGINT')
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
