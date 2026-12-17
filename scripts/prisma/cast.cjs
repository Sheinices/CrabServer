const assert = require('node:assert/strict')

// Exercise the sender without contacting Google or any physical receivers.
// Test delayed media acknowledgement separately from the LOAD promise.
function fakeSdk() {
  let media
  const remote = { canSeek: true, canPause: true, duration: 72, currentTime: 45, isPaused: false }
  const session = {
    getCastDevice: () => ({ friendlyName: 'Local test' }),
    getMediaSession: () => media,
    async loadMedia(request) {
      window.sentMedia = request
      setTimeout(() => {
        media = { mediaSessionId: 1, media: request.media }
      }, 100)
    },
  }
  const context = {
    setOptions() {},
    addEventListener() {},
    async requestSession() {},
    getCurrentSession: () => session,
    endCurrentSession() {
      window.castStopped = true
    },
  }
  window.cast = {
    framework: {
      CastContext: { getInstance: () => context },
      CastContextEventType: {},
      RemotePlayerEventType: {},
      RemotePlayer: class {
        constructor() {
          return remote
        }
      },
      RemotePlayerController: class {
        addEventListener(type, update) {
          this.update = update
        }
        playOrPause() {
          remote.isPaused = !remote.isPaused
          this.update()
        }
        seek() {
          this.update()
        }
      },
    },
  }
  if (!window.chrome) window.chrome = {}
  window.chrome.cast = {
    AutoJoinPolicy: {},
    media: {
      MediaInfo: class {
        constructor(contentId, contentType) {
          Object.assign(this, { contentId, contentType })
        }
      },
      GenericMediaMetadata: class {},
      LoadRequest: class {
        constructor(media) {
          this.media = media
        }
      },
      HlsSegmentFormat: { FMP4: 'fmp4' },
      HlsVideoSegmentFormat: { FMP4: 'fmp4' },
    },
  }
  window.__onGCastApiAvailable(true)
}

module.exports = async function checkCast(page, base) {
  const mock = route => route.fulfill({
    contentType: 'text/javascript',
    body: '(' + fakeSdk.toString() + ')()',
  })
  const sdk = 'https://www.gstatic.com/**'
  const grant = base + '/cast/open'
  const localGrant = async route => {
    const response = await route.fetch()
    const json = await response.json()
    // The test server listens on loopback only. The receiver below is a
    // mock, so substitute a reserved address in the URL passed to the SDK.
    json.base = 'http://192.0.2.1'
    await route.fulfill({ response, json })
  }
  const context = page.context()
  const origin = 'https://receiver.example'
  const headers = { Origin: origin }
  const pending = context.waitForEvent('page')
  await context.route(sdk, mock)
  await context.route(grant, localGrant)
  let popup
  try {
    await page.click('#send-cast')
    popup = await pending
    popup.on('pageerror', error => console.error(error.message))
    await popup.click('#cast-start', { timeout: 5000 })
    await popup.locator('#cast-remote').waitFor({ timeout: 5000 })
    const sent = await popup.evaluate(() => window.sentMedia)
    assert.equal(sent.media.hlsVideoSegmentFormat, 'fmp4')
    assert(sent.currentTime >= 45)
    const target = new URL(sent.media.contentId)
    assert.equal(target.hostname, '192.0.2.1')
    assert.equal(target.searchParams.get('audio'), '1')
    const master = base + target.pathname + target.search
    const playlist = await fetch(master, { headers })
    assert.equal(playlist.status, 200)
    assert.equal(playlist.headers.get('access-control-allow-origin'), origin)
    const video = (await playlist.text()).split('\n').find(path => path.startsWith('/gst/'))
    assert.equal((await fetch(base + video, { headers })).status, 200)
    assert.equal((await fetch(master.replace('audio=1', 'audio=0'), { headers })).status, 403)
    assert.equal((await fetch(base + '/settings', { headers })).status, 403)
    await popup.click('#cast-toggle')
    assert.equal(await popup.textContent('#cast-toggle'), 'Продолжить')
    const closed = popup.waitForResponse(response => response.url().includes('/cast/close/'))
    await popup.click('#cast-stop')
    assert.equal((await closed).status(), 204)
    assert(await popup.evaluate(() => window.castStopped))
    assert.equal((await fetch(master, { headers })).status, 403)
    assert.equal((await fetch(base + video)).status, 404)
    console.log('OK Cast sender with simulated SDK, actual scoped HLS playback and cleanup')
  } catch (error) {
    if (popup && !popup.isClosed()) console.error('Cast window:', await popup.textContent('body'))
    throw error
  } finally {
    await popup?.close()
    await context.unroute(grant, localGrant)
    await context.unroute(sdk, mock)
  }
}
