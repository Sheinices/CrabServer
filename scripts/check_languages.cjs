// UI translations are local. Switching languages must never write settings,
// discard another tab's draft or translate user-supplied strings.
'use strict'

const assert = require('node:assert/strict')
const { join } = require('node:path')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

function settingsLayoutIssues() {
  const issues = []
  const view = document.querySelector('#view-settings')
  const visible = selector => Array.from(view.querySelectorAll(selector)).filter(el => el.clientWidth)
  const elements = visible('[role=tab], .settings-tabs, .settings-footer button, h2, .cselect-value')
  for (const element of elements) {
    if (element.scrollWidth > element.clientWidth + 2) {
      issues.push('Clipped ' + (element.id || element.textContent.trim()))
    }
  }

  // WebKit can paint a fieldset legend on the border, outside the padded area.
  for (const section of visible('fieldset.pref-panel')) {
    const heading = document.getElementById(section.getAttribute('aria-labelledby'))
    const panel = section.getBoundingClientRect()
    const title = heading?.getBoundingClientRect()
    if (!title || Math.min(title.top - panel.top, title.left - panel.left, panel.right - title.right) < 12) {
      issues.push('Misaligned heading ' + (heading?.id || section.id))
    }
  }

  const buttons = visible('.settings-footer button')
  const rows = new Set(buttons.map(button => Math.round(button.getBoundingClientRect().top)))
  if (rows.size > 1) issues.push('Footer actions wrap')
  if (document.documentElement.scrollWidth > innerWidth + 1) issues.push('Page overflow')
  return issues
}

async function inspect(engine, address, gst) {
  const browser = await engine.launch()
  const errors = []
  const writes = []
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 800 } })
    page.setDefaultTimeout(7500)
    page.on('pageerror', error => errors.push(error.message))
    page.on('request', req => {
      if (req.method() !== 'POST') return
      const body = JSON.parse(req.postData() || '{}')
      if (!['list', 'summary', 'get', 'defaults', 'discovery'].includes(body.action)) writes.push(req.url())
    })
    const language = page.locator('#panel-language')
    const select = page.locator('label:has(#panel-language) .cselect-trigger')
    const choose = async name => {
      await select.click()
      await page.getByRole('option', { name, exact: true }).click()
    }
    await page.goto(address + '/#settings')
    await page.locator('#config').waitFor()
    assert.equal(await page.locator('html').getAttribute('lang'), 'ru')
    const cache = page.locator('[name=CacheSize]')
    await cache.fill('96')
    await page.click('#tab-app')
    await choose('English')
    assert.equal(await language.inputValue(), 'ru')
    assert.equal(await cache.inputValue(), '96')
    await page.click('#tab-general')
    await page.click('#config .settings-footer .cancel')
    assert.equal(await cache.inputValue(), '64')
    await page.click('#tab-app')
    await choose('English')
    await page.locator('html[lang=en] #app-settings').waitFor()
    assert.equal(await language.inputValue(), 'en')
    const leftovers = await page.evaluate(() => {
      const result = []
      const check = (v, name) => {
        if (name === 'about-name') return
        if (v && /[А-Яа-яЁё]/.test(v) && v.trim() !== 'Русский') result.push([name, v.trim()])
      }
      for (const element of document.body.querySelectorAll('*')) {
        for (const value of ['title', 'aria-label', 'placeholder', 'alt']) {
          check(element.getAttribute(value), value)
        }
        if (element.matches('#rows .card-title')) continue
        for (const child of element.childNodes) {
          if (child.nodeType === Node.TEXT_NODE) check(child.data, element.id || element.tagName)
        }
      }
      return result
    })
    assert.deepEqual(leftovers, [])
    const tabs = ['general', 'advanced', 'search', 'app', 'waf']
    if (gst) tabs.push('gst')
    const widths = [320, 390, 768, 921, 1080, 1280]
    for (const width of widths) {
      await page.setViewportSize({ width, height: 810 })
      for (const tab of tabs) {
        const button = page.locator('#tab-' + tab)
        await button.click()
        const issues = await page.evaluate(settingsLayoutIssues)
        assert.deepEqual(issues, [], [engine.name(), tab, width, ...issues].join(' '))
        if (process.env.CRAB_TEST_SHOTS && [320, 1280].includes(width) && ['app', 'general', 'gst'].includes(tab)) {
          await page.screenshot({ path: join(process.env.CRAB_TEST_SHOTS, engine.name() + '-' + tab + '-' + width + '.png') })
        }
      }
    }
    await page.goto(address + '/#about')
    await page.locator('#view-about').waitFor()
    assert.ok((await page.locator('#guide').innerText()).includes('--lan'))
    assert.equal(await page.locator('#about-name').textContent(), 'Настройки')
    assert.ok(await page.locator('#about-readers').isVisible())
    assert.equal(await page.locator('#about-readers').textContent(), '0 / 48')
    await page.goto(address + '/')
    const title = page.locator('#rows .card-title')
    await title.waitFor()
    assert.equal(await title.textContent(), 'Настройки')
    await page.goto(address + '/#add')
    await page.locator('#view-add').waitFor()
    await page.fill('#add-title', 'Фильм')
    assert.equal(await page.inputValue('#add-title'), 'Фильм')
    await page.goto(address + '/#settings/app')
    await choose('Русский')
    await page.locator('html[lang=ru] #app-settings').waitFor()
    assert.equal(await language.inputValue(), 'ru')
    assert.deepEqual(errors, [])
    assert.deepEqual(writes, [])
    console.log(engine.name(), 'RU/EN, drafts, local preferences and layout at', widths.length, 'widths OK')
  } finally {
    await browser.close()
  }
}

async function main() {
  const args = ['--offline', '--lan', '--max-readers', '48']
  const worker = process.env.CRAB_TEST_GST_WORKER
  if (worker) args.push('--gst', '--gst-worker', worker)
  await withServer(args, async ({ address, request }) => {
    await request('/settings', { action: 'set', sets: { FriendlyName: 'Настройки' } })
    await request('/torrents', {
      action: 'add',
      link: 'magnet:?xt=urn:btih:' + '63'.repeat(20),
      title: 'Настройки',
      save_to_db: true,
    })
    for (const engine of [chromium, webkit]) await inspect(engine, address, worker)
  })
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
