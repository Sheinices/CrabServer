const assert = require('node:assert/strict')
const checkCast = require('./cast.cjs')

// Only use the loopback seeder and the disposable server from check_prisma.cjs.
module.exports = async function checkPanel(page, base, magnet, uhd) {
  const post = async (path, body) => {
    const response = await fetch(base + path, { method: 'POST', body: JSON.stringify(body) })
    assert.equal(response.status, 200, path)
    return response
  }
  const server = await (await fetch(base + '/version')).json()
  assert(server.admin && server.offline && !server.read_only)
  assert.equal(await (await fetch(base + '/echo')).text(), 'CrabServer ' + server.version)
  const add = await post('/torrents', { action: 'add', link: magnet, title: 'Проверка панели' })
  const { hash } = await add.json()
  await post('/viewed', { action: 'set', hash, file_index: 1, timecode: 16 })
  await page.goto(base + '/#/torrent/' + hash)
  const wait = condition => page.waitForFunction(condition, undefined, { timeout: 25000 })
  await page.locator('#quick-play').waitFor()
  await page.locator('#video').evaluate(video => {
    video.muted = true
  })
  await page.click('#quick-play')
  await wait(() => {
    const video = document.querySelector('#video')
    return video.currentTime >= 16.25 && !video.seeking && !video.paused
  })
  const info = await page.locator('#video').evaluate(video => [video.videoWidth, video.videoHeight])
  assert.deepEqual(info, uhd ? [3840, 2160] : [1280, 720])
  assert.equal(await page.locator('#audio-track option').count(), uhd ? 9 : 2)
  await page.locator('#piece-grid span').first().waitFor()
  await page.focus('#piece-grid')
  await page.keyboard.press('End')
  const grid = page.locator('#piece-grid')
  assert.equal(await grid.getAttribute('aria-valuenow'), await grid.getAttribute('aria-valuemax'))
  await page.click('#peer-list summary')
  await page.locator('#peer-rows tr').first().waitFor()
  await page.click('#peer-list summary')
  await page.locator('#peer-rows tr').first().waitFor({ state: 'detached' })

  // A second viewer of the same file must keep their own session.
  const secondId = hash + '.other'
  const second = await fetch(base + '/gst/' + hash + '/master.m3u8?index=1&sid=other')
  assert.equal(second.status, 200)
  await second.text()
  await page.locator('#video').evaluate(video => {
    video.pause()
    video.currentTime = 45
  })
  await wait(() => {
    const video = document.querySelector('#video')
    return !video.seeking && video.readyState >= 2 && Math.abs(video.currentTime - 45) < 0.25
  })
  await page.selectOption('#subtitle-track', '0')
  await page.selectOption('#audio-track', '1')
  await wait(() => {
    const video = document.querySelector('#video')
    return !video.seeking && video.readyState >= 2 && Math.abs(video.currentTime - 45) < 0.25
  })
  assert(await page.locator('#video').evaluate(video => video.paused))
  await page.locator('#video').evaluate(video => video.play())
  await wait(() => {
    const video = document.querySelector('#video')
    return video.currentTime > 45.25 && Array.from(video.textTracks).some(track =>
      Array.from(track.activeCues || []).some(cue => cue.text.includes('Проверка перемотки')),
    )
  })
  assert.equal(await page.inputValue('#audio-track'), '1')
  assert.equal(await page.inputValue('#subtitle-track'), '0')
  await page.locator('#video').evaluate(video => video.pause())
  for (const width of [1280, 760, 390, 320]) {
    await page.setViewportSize({ width, height: 820 })
    const fits = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)
    assert(fits, 'Player overflows at ' + width)
  }
  await page.setViewportSize({ width: 1280, height: 820 })
  if (!uhd && server.cast) await checkCast(page, base)
  const removed = page.waitForResponse(response => response.url().includes('/gst/remove?hash=' + hash + '.web-'))
  await page.click('#close-player')
  assert.equal((await removed).status(), 200)
  const checkOther = await fetch(base + '/gst/' + secondId + '/heartbeat', { method: 'HEAD' })
  assert.equal(checkOther.status, 204)
  assert.equal((await fetch(base + '/gst/remove?id=' + secondId)).status, 200)
  await page.goto(base + '/#/')
  await post('/torrents', { action: 'drop', hash })
  console.log('OK panel, cache, peers, resume, audio switch on pause, captions, isolated sessions', info)
}
