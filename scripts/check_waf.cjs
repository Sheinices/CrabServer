// Run against a temporary offline server. Never change the running user's rules.
'use strict'

const assert = require('node:assert/strict')
const { readFile } = require('node:fs/promises')
const { join } = require('node:path')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

async function checkPro(page, address, gst) {
  const pro = page.locator('#pro-mode')
  const advanced = page.locator('#tab-advanced')
  const number = page.locator('#num-CacheSize')
  const slider = page.locator('[data-for="CacheSize"]')
  const draft = page.locator('[name=ConnectionsLimit]')
  await page.goto(address + '/#settings')
  await page.locator('#config').waitFor()
  await page.locator('.pro-switch > span').click()
  assert(!await pro.isChecked())
  assert(await number.isHidden())
  assert(await advanced.isDisabled())
  assert(await page.locator('#tab-gst').isDisabled())
  assert(await page.locator('#tab-waf').isEnabled())
  await slider.press('ArrowRight')
  assert.equal(await number.inputValue(), '68')
  assert.match(await page.locator('.range-value').first().textContent(), /68/)
  await page.locator('#config .cancel').click()
  await page.locator('#tab-general').press('ArrowRight')
  assert(await page.locator('#catalogs').isVisible())
  await pro.press('Space')
  await advanced.click()
  await draft.fill('31')
  await pro.uncheck()
  assert(await page.locator('#config').isVisible())
  assert.equal(new URL(page.url()).hash, '#settings')
  await pro.check()
  assert(await draft.isVisible())
  assert.equal(await draft.inputValue(), '31')
  await page.locator('#advanced .settings-footer .cancel').click()
  if (gst) {
    await page.locator('#tab-gst').click()
    await pro.uncheck()
  } else {
    await pro.uncheck()
  }
  await page.reload()
  await page.locator('#config').waitFor()
  assert(await number.isHidden())
  assert(!await pro.isChecked())
  await page.goto(address + '/#settings/advanced')
  await page.waitForFunction(() => location.hash === '#settings')
  assert(await page.locator('#config').isVisible())
  await page.setViewportSize({ width: 390, height: 820 })
  await page.locator('.topbar .pro-switch').click()
  assert(await number.isVisible())
  await page.setViewportSize({ width: 1280, height: 820 })
  assert(await page.locator('#settings-switcher #pro-mode').isChecked())
  assert(await advanced.isEnabled())
}

function wafLayoutIssues() {
  const issues = []
  const form = document.querySelector('#waf-settings')
  const visible = selector => Array.from(form.querySelectorAll(selector)).filter(el => el.clientWidth)
  const elements = visible(
    '.waf-nav, .waf-filters, .waf-row, .waf-client, .waf-metric, button, .cselect-value'
  )
  for (const element of elements) {
    if (element.scrollWidth > element.clientWidth + 2) {
      issues.push('Clipped ' + (element.id || element.className))
    }
  }

  for (const label of visible('.field > span:first-child, .field > label:first-child')) {
    const column = label.parentElement.getBoundingClientRect()
    if (Math.abs(label.getBoundingClientRect().left - column.left) > 1) {
      issues.push('Misaligned ' + label.textContent.trim())
    }
  }

  const [first] = visible('#waf-visitors .waf-client')
  if (first) {
    const top = first.getBoundingClientRect().top
    const bans = document.querySelector('#waf-ban-list').getBoundingClientRect()
    if (top >= innerHeight || top >= bans.top) {
      issues.push('Client activity below the fold or after the ban form')
    }
  }
  if (document.documentElement.scrollWidth > innerWidth + 1) issues.push('Page overflow')
  return issues
}

async function checkWaf({ page, address, request, engine }) {
  const section = name => page.locator('[data-waf-view="' + name + '"]').click()
  const policy = key => page.locator('[data-policy="' + key + '"]')
  const save = page.locator('#waf-settings .settings-footer .primary')
  const saveRules = async (confirm = false) => {
    const saved = page.waitForResponse(response => response.url().endsWith('/waf?checked=true'))
    await save.click()
    if (confirm) await page.locator('#confirm-ok').click()
    const result = await saved
    assert.equal(result.status(), 200, await result.text())
    await page.locator('#waf-settings:not(.dirty):not([aria-busy])').waitFor()
  }
  const guest = async agent => {
    const result = await fetch(address + '/echo', { headers: { 'User-Agent': agent } })
    return result.status
  }
  const rows = page.locator('#waf-events .waf-entry')
  await page.locator('#tab-waf').click()
  await rows.first().waitFor()
  await section('access')
  const builtin = await page.locator('#waf-builtin-list li').allTextContents()
  assert.equal(builtin.length, 33)
  assert(builtin.includes('zorya-tv.pages.dev'))
  assert(!builtin.includes('jac.red'))
  const anySite = page.locator('[name=allow_all_players]')
  const playerSites = page.locator('[name=player_origins]')
  const probe = async origin => {
    const result = await fetch(address + '/echo', { headers: { Origin: origin } })
    return result.status
  }
  assert(await anySite.isChecked())
  assert(await playerSites.isHidden())
  assert(await page.locator('#waf-player-warning').isVisible())
  assert.equal(await probe('https://mirror.example'), 200)
  await anySite.uncheck()
  await playerSites.fill('player.example\nhttps://tv.example:8443')
  await saveRules()
  assert.equal(await probe('https://mirror.example'), 403)
  assert.equal(await probe('http://player.example'), 200)
  assert.equal(await probe('https://tv.example:8443'), 200)
  await anySite.check()
  await page.locator('#waf-settings .settings-footer .cancel').click()
  assert.equal(await playerSites.inputValue(), 'player.example\nhttps://tv.example:8443')
  assert(!await anySite.isChecked())
  await anySite.check()
  await saveRules()
  assert.equal(await probe('https://mirror.example'), 200)
  assert.equal(await probe('https://bylampa.online'), 200)
  assert.equal(await probe('https://torrstream.online'), 200)
  assert.equal(await probe('https://lampa.click'), 403)
  const rules = page.locator('#waf-settings [name=referers]')
  await rules.fill('local-rule.example')
  await section('protection')
  await page.check('[data-bot=ai]')
  await policy('allow_agents').fill('FriendlyHelper')
  await policy('extra_traps').fill('/qa-sentinel')
  await policy('trap_threshold').fill('4')
  await section('journal')
  await saveRules()
  assert.equal(await guest('GPTBot/1'), 403)
  assert.equal(await guest('GPTBot/1 FriendlyHelper'), 200)
  await request('/waf/control', { action: 'clear' })
  for (let i = 0; i < 205; i++) await guest('VLC/3')
  await guest('Googlebot')
  const marked = await fetch(address + '/qa-sentinel/hidden-token?private=hidden-token', {
    headers: { Referer: 'https://trap.example/hidden-token' },
  })
  assert.equal(marked.status, 404)
  const rejected = await fetch(address + '/version', {
    headers: { 'X-Lampa-Origin': 'https://third.zorya-tv.pages.dev/example' },
  })
  assert.equal(rejected.status, 403)
  await page.click('#waf-refresh')
  await page.locator('#waf-count-traps', { hasText: '1' }).waitFor()

  // Both navigation levels and the column names must stay usable in a long log.
  await rows.nth(20).scrollIntoViewIfNeeded()
  const nav = await page.locator('.waf-nav').boundingBox()
  const tabs = await page.locator('.settings-switcher').boundingBox()
  const columns = await page.locator('#waf-journal .waf-columns').boundingBox()
  assert(nav.y >= tabs.y + tabs.height - 1)
  assert(columns.y >= nav.y + nav.height - 1)
  assert(columns.y + columns.height < page.viewportSize().height)

  await page.locator('#waf-older').click()
  await page.locator('#waf-newest').waitFor()
  const fullExport = page.waitForEvent('download')
  await page.click('#waf-export')
  const history = JSON.parse(await readFile(await (await fullExport).path(), 'utf8'))
  assert.equal(history.filter(event => event.client.name === 'VLC').length, 205)
  assert.equal(new Set(history.map(event => event.id)).size, history.length)
  await page.locator('#waf-newest').click()
  await page.locator('#waf-older').waitFor()
  await page.click('[data-waf-kind=denied]')
  await page.waitForFunction(() => document.querySelectorAll('#waf-events details').length === 2)
  await page.click('[data-waf-kind=traps]')
  await page.waitForFunction(() => document.querySelectorAll('#waf-events details').length === 1)
  await rows.first().locator('summary').click()
  await page.locator('#waf-events .waf-facts').waitFor()
  assert.match(await rows.innerText(), /trap\.example/)
  assert(!((await rows.innerText()).includes('hidden-token')))
  const download = page.waitForEvent('download')
  await page.click('#waf-export')
  const data = await readFile(await (await download).path(), 'utf8')
  assert.equal(JSON.parse(data)[0].trap, '/qa-sentinel')
  assert(!data.includes('hidden-token'))
  await page.getByRole('button', { name: 'Запретить домен', exact: true }).click()
  assert.equal(await rules.inputValue(), 'local-rule.example\ntrap.example')
  assert.equal((await request('/waf')).referers, 'local-rule.example')
  await page.locator('#waf-settings .cancel').click()
  assert.equal(await rules.inputValue(), 'local-rule.example')
  await section('clients')
  await page.click('[data-waf-group=sites]')
  const sites = page.locator('#waf-visitors .waf-client', { hasText: 'trap.example' })
  await sites.getByRole('button', { name: 'Запросы', exact: true }).click()
  await page.waitForFunction(() => document.querySelectorAll('#waf-events details').length === 1)
  await rows.first().filter({ hasText: 'trap.example' }).waitFor()
  await section('clients')
  await page.click('[data-waf-group=agents]')
  const bot = page.locator('#waf-visitors .waf-client', { hasText: 'Googlebot' })
  await bot.getByRole('button', { name: 'Настроить категорию' }).click()
  assert(await page.locator('[data-bot=search]').isVisible())
  assert(!await page.locator('[data-bot=search]').isChecked())
  await section('clients')
  await bot.getByRole('button', { name: 'Запросы', exact: true }).click()
  await rows.first().filter({ hasText: 'Googlebot' }).waitFor()
  await section('clients')
  await page.click('[data-waf-group=clients]')
  await page.fill('#waf-ban-ip', '192.0.2.90')
  await page.click('#waf-ban')
  await page.click('#confirm-ok')
  const ban = page.locator('#waf-bans .waf-client', { hasText: '192.0.2.90' })
  await ban.waitFor()
  await ban.locator('button').click()
  await ban.waitFor({ state: 'detached' })
  await section('journal')
  await page.click('[data-waf-kind=all]')
  await page.fill('#waf-query', 'third.zorya-tv')
  await page.locator('#waf-events .waf-entry', { hasText: 'third.zorya-tv' }).waitFor()
  await page.waitForFunction(() => document.querySelectorAll('#waf-events details').length === 1)
  await page.fill('#waf-query', '')
  await page.waitForFunction(() => document.querySelectorAll('#waf-events details').length > 1)
  await page.click('#waf-clear')
  await page.click('#confirm-ok')
  await page.waitForFunction(() => document.querySelector('#waf-count-traps').textContent === '0')
  await section('protection')
  await policy('journal').selectOption('off')
  await saveRules(true)
  await section('journal')
  await page.locator('#waf-policy-note', { hasText: 'Журнал выключен' }).waitFor()
  await section('protection')
  await page.click('#waf-settings .defaults')
  await page.click('#confirm-ok')
  await page.locator('#waf-settings .defaults:enabled').waitFor()
  assert.equal((await request('/waf')).protection.journal, 'all')
  assert.equal((await request('/waf')).referers, '')

  for (const language of ['ru', 'en']) {
    await page.evaluate(lang => localStorage.setItem('crabserver-language', lang), language)
    await page.reload()
    await rows.first().waitFor()
    const pause = page.locator('#waf-pause')
    const pauseName = language === 'ru' ? 'Пауза' : 'Pause'
    assert.equal(await pause.getAttribute('title'), pauseName)
    await pause.click()
    assert.equal(await pause.locator('use').getAttribute('href'), '#ic-play')
    assert.equal(await pause.getAttribute('title'), language === 'ru' ? 'Продолжить' : 'Resume')
    await pause.click()
    assert.equal(await pause.locator('use').getAttribute('href'), '#ic-pause')

    for (const width of [320, 390, 740, 1280]) {
      await page.setViewportSize({ width, height: 840 })
      for (const name of ['journal', 'clients', 'access', 'protection']) {
        await section(name)
        if (name === 'clients') {
          await page.locator('#waf-visitors .waf-client').first().waitFor()
        }
        const issues = await page.evaluate(wafLayoutIssues)
        assert.deepEqual(issues, [], [engine.name(), language, name, width, ...issues].join(' '))
        if (name === 'clients' && width === 390) {
          await page.click('#waf-show-bans')
          await page.locator('#waf-ban-title:focus').waitFor()
          await page.click('#waf-back-clients')
          await page.locator('#waf-show-bans:focus').waitFor()
          assert.equal(await page.evaluate(() => window.scrollY), 0)
        }
        if (language === 'en') {
          const content = await page.locator('#waf-' + name).innerText()
          assert.doesNotMatch(content, /[А-Яа-яЁё]/)
        }
        if (process.env.CRAB_TEST_SHOTS && [390, 1280].includes(width) && language === 'ru') {
          const file = engine.name() + '-' + name + '-' + width + '.png'
          await page.screenshot({ path: join(process.env.CRAB_TEST_SHOTS, file), caret: 'initial' })
        }
      }
    }
  }
}

async function main() {
  const worker = process.env.CRAB_TEST_GST_WORKER
  const args = ['--offline', '--lan']
  if (worker) args.push('--gst', '--gst-worker', worker)
  for (const engine of [webkit, chromium]) {
    const browser = await engine.launch()
    try {
      await withServer(args, async test => {
        const page = await browser.newPage({ viewport: { width: 1280, height: 820 } })
        page.setDefaultTimeout(7500)
        const errors = []
        page.on('pageerror', error => errors.push(error.message))
        await checkPro(page, test.address, Boolean(worker))
        await checkWaf({ page, engine, ...test })
        assert.deepEqual(errors, [])
        console.log(engine.name(), 'Pro, WAF rules, journal, filters, blocks, export, RU/EN and four widths OK')
      })
    } finally {
      await browser.close()
    }
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
