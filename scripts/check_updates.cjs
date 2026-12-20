// Exercise the real panel and local permission checks with simulated GitHub responses.
'use strict'

const assert = require('node:assert/strict')
const { join } = require('node:path')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

async function inspect(engine, address, language) {
  const browser = await engine.launch()
  const errors = []
  const commands = []
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 } })
    page.on('pageerror', error => errors.push(error.message))
    page.setDefaultTimeout(8500)
    await page.addInitScript(lang => localStorage.setItem('crabserver-language', lang), language)
    const version = await (await fetch(address + '/version')).json()
    const status = {
      current: version.version,
      latest: '3.12.8',
      tag: 'v3.12.8',
      available: true,
      installable: true,
      archive: 'CrabServer-macos-arm64-gst.zip',
      size: 15000000,
      received: 0,
      phase: 'idle',
      error: null,
    }
    await page.route('**/updates', async route => {
      const request = route.request()
      if (request.method() === 'POST') {
        const command = request.postDataJSON()
        commands.push(command)
        if (command.action === 'install') {
          status.phase = 'downloading'
          status.received = 7500000
        }
        if (command.action === 'cancel') status.phase = 'idle'
      }
      await route.fulfill({ json: status })
    })
    const screenshot = async name => {
      if (process.env.CRAB_TEST_SCREENSHOTS && engine === chromium && language === 'ru') {
        await page.screenshot({
          path: join(process.env.CRAB_TEST_SCREENSHOTS, name + '.png'),
          animations: 'disabled',
        })
      }
    }
    const layout = async () => {
      for (const width of [320, 375, 600, 820, 1024, 1280]) {
        await page.setViewportSize({ width, height: 800 })
        const clipped = await page.evaluate(() => {
          const controls = '#update-banner, #update-panel, .update-actions, .update-actions > *, #update-title'
          return [document.documentElement, ...document.querySelectorAll(controls)]
            .filter(el => el.clientWidth && el.scrollWidth > el.clientWidth + 2)
            .map(el => el.id || el.nodeName)
        })
        assert.deepEqual(clipped, [], engine.name() + ' ' + language + ' width ' + width)
        if (width === 375 && page.url().endsWith('#about')) {
          await screenshot(status.installable ? 'update-narrow' : 'update-setup-narrow')
        }
      }
    }
    await page.goto(address)
    await page.locator('#update-banner').waitFor()
    assert.deepEqual(commands, [{ action: 'check' }])
    assert.match(await page.textContent('#update-banner-title'), /3\.12\.8/)
    assert.equal(await page.textContent('#update-now'), language === 'ru' ? 'Обновить сервер' : 'Update server')
    await layout()
    await screenshot('update-library')
    await page.click('#update-later')
    await page.reload()
    await page.locator('#update-badge').waitFor()
    assert(await page.isHidden('#update-banner'))
    await page.click('#nav-about')
    await page.locator('#update-panel').waitFor()
    await layout()
    await screenshot('update-about')
    await page.click('#update-install')
    await page.locator('#confirm-dialog[open]').waitFor()
    assert.match(await page.textContent('#confirm-body'), /SHA-256/)
    await page.keyboard.press('Escape')
    await page.locator('#confirm-dialog').waitFor({ state: 'hidden' })
    assert(page.url().endsWith('#about'))
    assert(!commands.some(c => c.action === 'install'))
    await page.click('#update-install')
    await page.click('#confirm-ok')
    await page.locator('#update-progress').waitFor()
    assert.equal(await page.locator('#update-progress').getAttribute('value'), '50')
    assert.deepEqual(commands.at(-1), { action: 'install', version: status.latest })
    status.phase = 'waiting'
    await page.locator('#update-progress').waitFor({ state: 'hidden' })
    assert.match(await page.textContent('#update-note'), /минут|minute/)
    await page.click('#update-cancel')
    await page.locator('#update-install').waitFor()
    assert.equal(commands.at(-1).action, 'cancel')
    status.installable = false
    status.blocked = 'setup'
    await page.click('#update-check')
    await page.locator('#update-install').waitFor({ state: 'hidden' })
    assert.deepEqual(commands.at(-1), { action: 'check', manual: true })
    assert(await page.isVisible('#update-release'))
    assert.match(await page.textContent('#update-note'), /--configure/)
    assert.match(await page.getAttribute('#update-help', 'href'), /#install--/)
    await layout()
    status.blocked = 'local'
    await page.click('#update-check')
    await page.locator('#update-note').filter({ hasText: /локальному|local dashboard/ }).waitFor()
    status.blocked = null
    status.installable = true
    status.error = 'install'
    await page.click('#update-check')
    await page.locator('#update-panel[data-error]').waitFor()
    assert.match(await page.textContent('#update-title'), /журнал|update log/)
    assert(await page.isVisible('#update-install'))
    status.error = null
    status.available = false
    status.checked_at = Math.floor(Date.now() / 1000)
    await page.click('#update-check')
    await page.locator('#update-badge').waitFor({ state: 'hidden' })
    assert.match(await page.textContent('#update-title'), /актуальная|up to date/)
    status.error = 'check'
    await page.click('#update-check')
    await page.locator('#update-panel[data-error]').waitFor()
    assert.match(await page.textContent('#update-title'), /GitHub/)
    assert.deepEqual(errors, [])
    console.log(engine.name(), language, 'notice, layout, confirmation, progress, cancellation, manual update, errors OK')
  } finally {
    await browser.close()
  }
}

async function main() {
  await withServer(['--offline'], async ({ address }) => {
    assert.equal((await (await fetch(address + '/version')).json()).updates, false)
    assert.equal((await fetch(address + '/updates')).status, 404)
  })
  await withServer([], async ({ address }) => {
    const response = await fetch(address + '/updates')
    assert.equal(response.status, 200)
    assert.equal(response.headers.get('cache-control'), 'no-store')
    assert.equal((await response.json()).installable, false)
    for (const origin of [null, 'https://prisma.ws', 'https://lampa.mx']) {
      const headers = { 'content-type': 'application/json' }
      if (origin) headers.origin = origin
      const attempt = await fetch(address + '/updates', {
        method: 'POST',
        headers,
        body: JSON.stringify({ action: 'install', version: '3.12.8' }),
      })
      assert.equal(attempt.status, 403)
    }
    for (const engine of [chromium, webkit]) {
      for (const language of ['ru', 'en']) await inspect(engine, address, language)
    }
  })
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
