// Exercise the real panel on loopback without announcing services or opening a player.
'use strict'

const assert = require('node:assert/strict')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

async function save(page, form) {
  await page.locator('button.primary[form="' + form + '"]').click()
  await page.locator('#' + form + ':not(.dirty):not([aria-busy])').waitFor()
}

async function checkBonjour(page, { address, request }) {
  // Saved but disconnected networks must remain selectable on a loopback-only server.
  const sets = { MDNSInterfaces: ['en0', 'Ethernet 2'] }
  await request('/settings', { action: 'set', sets })
  await page.goto(address + '/#settings/advanced')
  const toggle = page.locator('[name=EnableBonjour]')
  const host = page.locator('[name=MDNSHostname]')
  await toggle.waitFor()
  assert.ok(await host.isHidden())
  await toggle.check()
  assert.match(await host.getAttribute('placeholder'), /^crabserver-[a-f0-9]{8}\.local$/)
  await host.fill('bad.example.com')
  assert.ok(await host.evaluate(input => !input.validity.valid))
  await toggle.uncheck()
  await toggle.check()
  assert.equal(await host.inputValue(), '')
  await host.fill('Cinema.LOCAL')
  await page.locator('[name=MDNSInterfaces][value=en0]').uncheck()
  await save(page, 'network-settings')
  const saved = await request('/settings', { action: 'get' })
  assert.equal(saved.EnableBonjour, true)
  assert.equal(saved.MDNSHostname, 'cinema')
  assert.deepEqual(saved.MDNSInterfaces, ['Ethernet 2'])
  await page.reload()
  await host.waitFor()
  assert.equal(await host.inputValue(), 'cinema')
  const network = page.locator('[name=MDNSInterfaces]')
  assert.ok(await network.isChecked())
  await host.fill('')
  await network.uncheck()
  await save(page, 'network-settings')
  const auto = await request('/settings', { action: 'get' })
  assert.equal(auto.MDNSHostname, '')
  assert.deepEqual(auto.MDNSInterfaces, [])
}

async function checkStartup(page, { address, request }) {
  await page.goto(address + '/#settings/advanced')
  await page.locator('[name=EnableBonjour]').check()
  const host = page.locator('[name=MDNSHostname]')
  const network = page.locator('[name=MDNSInterfaces]')
  assert.equal(await host.inputValue(), 'cinema')
  assert.ok(await host.isDisabled())
  assert.ok(await network.isChecked())
  assert.ok(await network.isDisabled())
  await save(page, 'network-settings')
  const saved = await request('/settings', { action: 'get' })
  assert.equal(saved.EnableBonjour, true)
  assert.equal(saved.MDNSHostname, '')
  assert.deepEqual(saved.MDNSInterfaces, [])
}

async function checkSmartStart(page, { address, request }) {
  const before = await request('/settings', { action: 'get' })
  assert.equal(before.SmartStart, false)
  await page.goto(address + '/#settings/general')
  const toggle = page.locator('[name=SmartStart]')
  await toggle.waitFor()
  assert.equal(await toggle.isChecked(), false)
  await toggle.check()
  await save(page, 'config')
  const saved = await request('/settings', { action: 'get' })
  assert.equal(saved.SmartStart, true)
  assert.equal(saved.AdaptivePreload, before.AdaptivePreload)
  assert.equal(saved.ResponsiveMode, false)

  await page.reload()
  await toggle.waitFor()
  assert.ok(await toggle.isChecked())
  await toggle.uncheck()
  await save(page, 'config')
  assert.equal((await request('/settings', { action: 'get' })).SmartStart, false)
}

async function checkBatchUpload(page, { address, request }) {
  const file = (id, valid) => {
    const torrent = 'd4:infod6:lengthi5e4:name7:' + id +
      '.mp412:piece lengthi16384e6:pieces20:01234567890123456789ee'
    return {
      name: id + '.torrent',
      mimeType: 'application/x-bittorrent',
      buffer: Buffer.from(valid ? torrent : 'invalid'),
    }
  }
  await page.goto(address + '/#add')
  await page.locator('#choose').waitFor()
  await page.locator('#files').setInputFiles([file('100', true), file('101', false), file('102', true)])
  const notice = page.locator('#notice')
  await notice.waitFor()
  assert.match(await notice.textContent(), /101\.torrent/)
  const list = await request('/torrents', { action: 'list' })
  assert.deepEqual(list.map(item => item.name).sort(), ['100.mp4', '102.mp4'])
  assert.ok(await page.locator('#choose').isEnabled())
}

async function checkMovento(page, { address }) {
  const name = 'Кино & 100% #1.mkv'
  const torrent = 'd4:infod6:lengthi1e4:name' + Buffer.byteLength(name) + ':' +
    name + '12:piece lengthi16384e6:pieces20:01234567890123456789ee'
  const data = new FormData()
  data.append('file', new Blob([torrent]), 'test.torrent')
  data.append('save', 'true')
  const response = await fetch(address + '/torrent/upload', { method: 'POST', body: data })
  assert.ok(response.ok)
  const { hash } = await response.json()
  await page.goto(address + '/#' + hash)
  await page.locator('#file-list .file-actions').waitFor()
  const link = page.locator('#file-list a[href^="movento:"]')
  assert.equal(await link.count(), 0)
  await page.goto(address + '/#settings/app')
  await page.locator('label:has(#external-player) .cselect-trigger').click()
  await page.getByRole('option', { name: 'Movento', exact: true }).click()
  await save(page, 'app-settings')
  await page.reload()
  await page.locator('#app-settings').waitFor()
  assert.equal(await page.inputValue('#external-player'), 'movento')
  await page.goto(address + '/#' + hash)
  const stream = address + '/stream/' + encodeURIComponent(name) + '?link=' + hash + '&index=1&play'
  assert.equal(await link.getAttribute('href'), 'movento://x-callback-url/play?url=' + encodeURIComponent(stream))
}

async function main() {
  for (const engine of [chromium, webkit]) {
    const browser = await engine.launch()
    try {
      const page = await browser.newPage({ viewport: { width: 390, height: 840 } })
      page.setDefaultTimeout(7500)
      const errors = []
      page.on('pageerror', error => errors.push(error.message))
      await withServer(['--offline', '--lan'], async server => {
        await checkBonjour(page, server)
        await checkSmartStart(page, server)
        await checkBatchUpload(page, server)
        await checkMovento(page, server)
      })
      const args = ['--offline', '--lan', '--mdns-hostname', 'Cinema.local', '--mdns-interface', 'en0']
      await withServer(args, server => checkStartup(page, server))
      assert.deepEqual(errors, [])
      console.log(engine.name(), 'Bonjour, startup overrides, Smart start, batch uploads and Movento link OK')
    } finally {
      await browser.close()
    }
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
