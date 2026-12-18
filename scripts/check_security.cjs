// Isolated browser sign-in, permissions, device keys and enrollment.
'use strict'

const assert = require('node:assert/strict')
const { createHmac } = require('node:crypto')
const { writeFileSync } = require('node:fs')
const { join } = require('node:path')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

const password = 'local-test-password'

function codeFor(key) {
  const bits = Array.from(key, ch => 'ABCDEFGHIJKLMNOPQRSTUVWXYZ234567'.indexOf(ch).toString(2).padStart(5, '0'))
  const bytes = Buffer.from(bits.join('').match(/.{8}/g).map(group => parseInt(group, 2)))
  const step = Buffer.alloc(8)
  step.writeBigUInt64BE(BigInt(Math.floor(Date.now() / 30000)))
  const mac = createHmac('sha1', bytes).update(step).digest()
  return String((mac.readUInt32BE(mac[19] & 15) & 0x7fffffff) % 1000000).padStart(6, '0')
}

async function inspect(engine, address) {
  const browser = await engine.launch()
  const errors = []
  const page = await browser.newPage({ viewport: { width: 1280, height: 820 } })
  page.on('pageerror', e => errors.push(e.message))
  page.setDefaultTimeout(9000)

  async function snapshot(label) {
    if (process.env.CRAB_TEST_SHOTS) {
      const file = engine.name() + '-security-' + label + '.png'
      await page.screenshot({
        path: join(process.env.CRAB_TEST_SHOTS, file),
        fullPage: true,
        animations: 'disabled',
      })
    }
  }

  async function dimensions(label) {
    for (const width of [320, 390, 600, 768, 921, 1080, 1280]) {
      await page.setViewportSize({ width, height: 820 })
      const issues = await page.evaluate(() => {
        const nodes = document.querySelectorAll('.settings-switcher, [role=tab], #security-settings button, #security-content, #security-content input')
        const clipped = Array.from(nodes)
          .filter(e => e.clientWidth && e.scrollWidth > e.clientWidth + 2)
          .map(e => e.id || e.textContent.trim().slice(0, 40))
        if (document.documentElement.scrollWidth > innerWidth + 1) clipped.push('page')
        return clipped
      })
      if ([320, 390, 1280].includes(width)) await snapshot(label + '-' + width)
      assert.deepEqual(issues, [], [engine.name(), label, width, ...issues].join(' '))
    }
  }

  const user = page.locator('#username')
  const go = name => page.click('[data-section="' + name + '"]')
  const submit = () => page.click('#security-content button[type=submit]')
  async function login() {
    await user.fill('owner')
    await page.fill('#password', password)
    await page.click('#submit')
  }
  try {
    await page.goto(address + '/#settings/security')
    await user.waitFor()
    await snapshot('login')
    await login()
    await page.locator('#security-settings .security-line').waitFor()
    await page.click('#tab-waf')
    await page.click('[data-waf-view="access"]')
    const strict = page.locator('[name=strict_playback]')
    await strict.waitFor()
    assert(!await strict.isChecked())
    assert(await page.locator('[name=allow_all_players]').isChecked())
    assert(await page.locator('#waf-player-warning').isHidden())
    await snapshot('players')
    for (const enabled of [true, false]) {
      await strict.setChecked(enabled)
      const saved = page.waitForResponse(response => response.url().endsWith('/waf?checked=true'))
      await page.click('#waf-settings .settings-footer .primary')
      const result = await saved
      assert.equal(result.status(), 200)
      assert.equal((await result.json()).strict_playback, enabled)
      await page.locator('#waf-settings:not(.dirty):not([aria-busy])').waitFor()
      assert.equal(await strict.isChecked(), enabled)
    }
    await page.click('#tab-security')
    await page.locator('#security-settings .security-line').waitFor()
    await dimensions('users')
    await page.click('#security-content .primary')
    await page.fill('#security-name', 'family')
    await page.fill('#security-password', 'temporary-family-password')
    await page.fill('#security-limit', '1')
    await page.click('#tab-general')
    await page.click('#confirm-cancel')
    assert.equal(await page.inputValue('#security-name'), 'family')
    await dimensions('edit')
    await submit()
    await page.locator('.security-line').filter({ hasText: 'family' }).waitFor()
    await go('devices')
    await page.click('#security-content .primary')
    await page.fill('#security-label', 'SberBox')
    await submit()
    const tokenElement = page.locator('.security-copy code').last()
    await tokenElement.waitFor()
    const key = await tokenElement.textContent()
    assert.match(key, /^cs1_[A-Za-z0-9_-]+$/)
    const check = () => fetch(address + '/version', { headers: { Authorization: 'Bearer ' + key } })
    assert.equal((await (await check()).json()).role, 'viewer')
    await page.click('#security-content .primary')
    await page.locator('#security-content .danger-btn').waitFor()
    assert.equal(await page.evaluate(token => {
      return (document.body.innerText + JSON.stringify(localStorage) + JSON.stringify(sessionStorage)).includes(token)
    }, key), false)
    await dimensions('devices')
    await page.click('#security-content .danger-btn')
    await page.click('#confirm-ok')
    await page.locator('.security-empty').waitFor()
    assert.equal((await check()).status, 401)
    await go('history')
    await page.locator('.security-failed').first().waitFor()
    await dimensions('history')
    await go('factor')
    await page.fill('#security-password', password)
    await submit()
    const setup = await page.locator('.security-secret').textContent()
    await page.fill('#security-code', codeFor(setup))
    await submit()
    const codes = page.locator('.security-codes code')
    await codes.first().waitFor()
    assert.equal(await codes.count(), 8)
    const recovery = await codes.first().textContent()
    await page.click('#tab-waf')
    await page.click('#confirm-cancel')
    assert.equal(await codes.first().textContent(), recovery)
    await page.evaluate(() => refresh())
    assert.equal(await codes.count(), 8)
    await page.click('#security-content .primary')
    await login()
    await page.fill('#code', recovery)
    await page.click('#submit')
    await page.locator('#security-settings .security-line').first().waitFor()
    assert.equal(await page.evaluate(value => document.body.innerText.includes(value), recovery), false)
    await page.click('#nav-logout')
    await user.waitFor()
    assert.deepEqual(errors, [])
    console.log(engine.name(), 'OK: sign-in, roles, keys, revocation, history, TOTP, recovery, logout, layouts')
  } catch (error) {
    console.error('Browser errors:', errors, 'page', page.url(), await page.locator('#security-error').allTextContents())
    throw error
  } finally {
    await browser.close()
  }
}

async function main() {
  const args = ['--offline', '--httpauth']
  if (process.env.CRAB_TEST_GST_WORKER) args.push('--gst', '--gst-worker', process.env.CRAB_TEST_GST_WORKER)
  for (const engine of [chromium, webkit]) {
    await withServer(args, ({ address }) => inspect(engine, address), {
      prepare(folder) {
        writeFileSync(join(folder, 'accs.db'), JSON.stringify({ owner: password }), { mode: 0o600 })
      },
    })
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
