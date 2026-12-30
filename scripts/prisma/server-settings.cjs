const assert = require('node:assert/strict')

// This test edits a fresh, offline instance owned by check_prisma.cjs.
module.exports = async function checkServerSettings(page, base) {
  const get = async (path, body) => {
    const options = body ? {
      method: 'POST',
      headers: { Origin: base, 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    } : {}
    const response = await fetch(base + path, options)
    assert.equal(response.status, 200, path)
    return response.json()
  }
  const settings = () => get('/settings', { action: 'get' })
  const info = await get('/version')
  assert(info.admin && info.offline && !info.read_only)
  const defaults = await get('/settings', { action: 'defaults' })
  assert.equal(defaults.DisableUpload, false)

  const field = name => page.locator('#view-settings [name="' + name + '"]')
  const tab = name => page.locator('#tab-' + name)
  const tabs = ['general', 'advanced', 'search', 'app', 'security', 'waf', 'gst']
  const save = async form => {
    const button = page.locator('.settings-footer [form="' + form + '"]')
    await button.click()
    await page.waitForSelector('#' + form + ':not(.dirty):not([aria-busy])')
    assert(await button.isDisabled())
  }
  const reset = async panel => {
    await page.click('#' + panel + ' .settings-footer .defaults')
    const path = panel === 'waf-settings' ? '/waf' : '/settings'
    const committed = page.waitForResponse(response => {
      return new URL(response.url()).pathname === path && response.request().method() === 'POST'
    })
    await page.click('#confirm-ok')
    assert.equal((await committed).status(), 200)
    await page.waitForSelector('#' + panel + ' .settings-footer .defaults:enabled')
  }
  await page.goto(base + '/#settings')
  await page.locator('#config').waitFor()
  const visible = await page.locator('.settings-tab:visible').evaluateAll(
    items => items.map(item => item.id),
  )
  assert.deepEqual(visible, tabs.map(name => 'tab-' + name))
  // The playback check enables position tracking before handing us the server.
  if ((await settings()).TrackTimecode !== defaults.TrackTimecode) {
    await reset('config')
  }
  assert.deepEqual(await settings(), defaults)

  // Input and keyboard changes update both the live breakdown and the draft.
  await page.check('[name=UseDisk][value=true]')
  await field('RemoveCacheOnDrop').check()
  await field('CacheSize').fill('96')
  assert.equal(await page.inputValue('[data-for=CacheSize]'), '96')
  await page.press('[data-for=ReaderReadAHead]', 'Home')
  assert.equal(await field('ReaderReadAHead').inputValue(), '5')
  await field('ReaderReadAHead').fill('75')
  await field('PreloadCache').fill('25')
  assert.match(await page.textContent('#cache-ahead'), /75%.*72 МиБ/)
  assert.match(await page.textContent('#cache-behind'), /25%.*24 МиБ/)
  assert.match(await page.textContent('#preload-size'), /24 МиБ/)
  assert.match(await tab('general').getAttribute('class'), /changed/)
  await page.evaluate(() => { location.hash = '#about' })
  await page.click('#confirm-cancel')
  assert.equal(await field('CacheSize').inputValue(), '96')
  await tab('advanced').click()
  await page.uncheck('#pro-mode')
  assert(await field('DefaultTrackers').isHidden())
  await page.check('#pro-mode')
  await field('DefaultTrackers').waitFor()
  const trackers = (await field('DefaultTrackers').inputValue()).split('\n')
  assert.equal(trackers.join('\n'), defaults.DefaultTrackers)
  assert.equal(new Set(trackers).size, 15)
  assert(trackers.includes('http://bt4.t-ru.org/ann?magnet'))
  assert(trackers.includes('udp://opentor.org:2710'))
  assert(trackers.includes('wss://tracker.openwebtorrent.com'))
  assert.equal(defaults.UseTrackerMirrors, true)
  assert(await field('UseTrackerMirrors').isChecked())
  await field('UseTrackerMirrors').uncheck()
  await field('RetrackersMode').selectOption('2')
  assert(await field('UseTrackerMirrors').isDisabled())
  await field('RetrackersMode').selectOption('1')
  assert.equal(await field('UseTrackerMirrors').isChecked(), false)
  assert(await field('TrackersListURL').isEnabled())
  assert(await field('WebTorrentSTUN').isHidden())
  await field('EnableWebTorrent').check()
  await field('WebTorrentSTUN').waitFor()
  await field('WebTorrentSTUN').fill('stun.example.org:3478')

  assert(await field('DisableTCP').isChecked())
  await field('DisableTCP').uncheck()
  await field('DisableUTP').uncheck()
  assert.equal(await page.locator('#network-settings').evaluate(form => form.checkValidity()), false)
  await field('DisableTCP').check()
  await field('DisableUTP').check()
  assert(await field('LPDIPv6').isDisabled())
  await field('EnableIPv6').check()
  await field('EnableLPD').check()
  await field('LPDIPv6').check()
  await field('ForceEncrypt').check()
  assert(await field('DisableUpload').isChecked())
  assert(await field('UploadRateLimit').isEnabled())
  await field('DisableUpload').uncheck()
  assert(await field('UploadRateLimit').isDisabled())
  await field('DisableUpload').check()
  await field('UploadRateLimit').fill('512')
  await field('EnableDebug').check()
  await field('ConnectionsLimit').fill('30')
  await page.click('.step-button[aria-controls=num-ConnectionsLimit]:last-child')
  assert.equal(await field('ConnectionsLimit').inputValue(), '31')
  await field('PeersListenPort').fill('443')
  assert.equal(await field('PeersListenPort').evaluate(input => input.checkValidity()), false)
  await field('PeersListenPort').fill('0')

  // Storage, advanced options and cache values are independent transactions.
  await field('viewed').selectOption('json')
  await page.click('#storage-save')
  await page.waitForSelector('#storage-settings:not(.dirty):not([aria-busy])')
  assert.deepEqual(await get('/storage/settings'), { settings: 'redb', viewed: 'json' })
  assert.deepEqual(await settings(), defaults)
  assert.match(await tab('advanced').getAttribute('class'), /changed/)
  await field('viewed').selectOption('redb')
  await page.click('#storage-save')
  await page.waitForSelector('#storage-settings:not(.dirty):not([aria-busy])')
  await save('network-settings')
  const advanced = {
    ...defaults,
    ConnectionsLimit: 31,
    DisableUpload: false,
    EnableDebug: true,
    EnableIPv6: true,
    EnableLPD: true,
    ForceEncrypt: true,
    LPDIPv6: true,
    UploadRateLimit: 512,
    UseTrackerMirrors: false,
    EnableWebTorrent: true,
    WebTorrentSTUN: 'stun.example.org:3478',
  }
  assert.deepEqual(await settings(), advanced)
  await tab('general').click()
  await field('ResponsiveMode').check()
  await save('config')
  assert.deepEqual(await settings(), {
    ...advanced,
    CacheSize: 96 * 1024 * 1024,
    PreloadCache: 25,
    ReaderReadAHead: 75,
    RemoveCacheOnDrop: false,
    ResponsiveMode: true,
    UseDisk: true,
  })
  await page.reload()
  await field('RemoveCacheOnDrop').waitFor()
  assert(await field('RemoveCacheOnDrop').isChecked())
  await field('CacheSize').fill('48')
  await page.click('#config .cancel')
  assert.equal(await field('CacheSize').inputValue(), '96')
  await reset('config')
  assert.deepEqual(await settings(), advanced)
  await tab('advanced').click()
  await field('DisableUpload').uncheck()
  await save('network-settings')
  await page.reload()
  await field('DisableUpload').waitFor()
  assert.equal(await field('DisableUpload').isChecked(), false)
  assert.equal(await field('UseTrackerMirrors').isChecked(), false)
  assert(await field('UploadRateLimit').isDisabled())
  assert.equal((await settings()).DisableUpload, true)
  await reset('advanced')
  assert.deepEqual(await settings(), defaults)
  assert(await field('UseTrackerMirrors').isChecked())
  assert(await field('DisableUpload').isChecked())
  assert(await field('UploadRateLimit').isEnabled())

  await tab('search').click()
  assert(await field('RutorAutoUpdate').isHidden())
  await field('EnableRutorSearch').check()
  await field('RutorAutoUpdate').check()
  assert(await page.locator('#rutor-update').isDisabled())
  assert.match(await page.textContent('#rutor-status'), /--offline/)
  await field('RutorURL').fill('https://example.invalid/rutor.ls')
  await page.click('#new-indexer')
  await page.fill('#indexers [data-key=Host]', 'https://example.invalid/torznab')
  await page.fill('#indexers [data-key=Name]', 'Test')
  await page.selectOption('#indexers select', 'manual')
  await page.fill('#indexers input[placeholder="2000,5000"]', '2000,5000')
  await save('catalogs')
  const catalog = await settings()
  assert.equal(catalog.RutorAutoUpdate, true)
  assert.equal(catalog.RutorURL, 'https://example.invalid/rutor.ls')
  const indexer = catalog.TorznabUrls[0]
  assert.equal(indexer.CatType, 'manual')
  assert.equal(indexer.Categories, '2000,5000')
  await reset('catalogs')

  await tab('app').click()
  await page.selectOption('#external-player', 'vlc')
  await save('app-settings')
  await page.reload()
  await page.locator('#app-settings').waitFor()
  assert.equal(await page.inputValue('#external-player'), 'vlc')
  await reset('app-settings')
  assert.equal(await page.inputValue('#external-player'), '')

  await tab('waf').click()
  await page.click('[data-waf-view="access"]')
  await field('blacklist').fill('192.0.2.1')
  await save('waf-settings')
  assert.equal((await get('/waf')).blacklist, '192.0.2.1')
  await reset('waf-settings')
  assert.equal((await get('/waf')).blacklist, '')
  assert.deepEqual(await settings(), defaults)
  assert.deepEqual(await get('/storage/settings'), { settings: 'redb', viewed: 'redb' })

  for (const width of [1240, 760, 390, 320]) {
    await page.setViewportSize({ width, height: 820 })
    for (const name of tabs) {
      await tab(name).click()
      const fits = await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)
      assert(fits, name + ' overflows at ' + width)
    }
  }
  await page.setViewportSize({ width: 1280, height: 820 })
  console.log('OK server settings, all tabs, four widths, storage, defaults, draft isolation')
}
