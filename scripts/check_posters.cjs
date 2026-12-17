// The only TMDB server contacted here is a loopback fixture with a test key.
'use strict'

const assert = require('node:assert/strict')
const { once } = require('node:events')
const { readFileSync } = require('node:fs')
const { createServer } = require('node:http')
const { join } = require('node:path')
const { setTimeout: delay } = require('node:timers/promises')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

const requests = []
const image = readFileSync(join(__dirname, '../web/favicon.png'))
const key = 'fixture-testing-credential'
const token = 'this.is.testing'

function serve(req, res) {
  const url = new URL(req.url, 'http://127.0.0.1')
  if (url.pathname === '/3/search/multi') {
    const name = url.searchParams.get('query')
    requests.push({ name, lang: url.searchParams.get('language') })
    if (name === 'Ошибка' || (
      url.searchParams.get('api_key') !== key && req.headers.authorization !== 'Bearer ' + token
    )) {
      res.writeHead(401).end(req.url)
      return
    }
    const results = [
      { media_type: 'person', name: 'Actor', poster_path: '/face.jpg' },
      { media_type: 'movie', title: name, release_date: '2021-01-21', poster_path: '/movie.jpg' },
      { media_type: 'tv', name: 'Другой вариант', first_air_date: '2023-02-13', poster_path: '/show.png' },
      { media_type: 'tv', name: 'Дубликат', poster_path: '/show.png' },
      { media_type: 'movie', title: 'Bad', poster_path: '/../../../test.png' },
    ]
    const send = () => res.end(JSON.stringify({ results: name === 'Ничего' ? [] : results }))
    if (name === 'Медленный') setTimeout(send, 3500)
    else send()
  } else if (url.pathname.startsWith('/images/t/p/w300/')) {
    res.writeHead(200, { 'Content-Type': 'image/png' }).end(image)
  } else {
    res.writeHead(404).end()
  }
}

async function check({ address, request, log }, browser, api) {
  const errors = []
  const page = await browser.newPage()
  page.setDefaultTimeout(7500)
  page.on('pageerror', error => errors.push(error.message))
  await page.goto(address + '/#add')
  await page.click('#add-posters a')
  const field = name => page.locator('[data-tmdb="' + name + '"]')
  await field('APIKey').fill(key)
  await field('APIURL').fill(api)
  await field('ImageURL').fill(api + '/images')
  await field('ImageURLRu').fill(api + '/missing')
  assert.equal(await field('AutoSearch').isChecked(), false)
  const save = async () => {
    await page.click('#app-settings .primary')
    await page.waitForSelector('#app-settings:not(.dirty):not([aria-busy])')
    await page.goto(address + '/#add')
  }
  await save()
  await page.fill('#add-title', 'Проверка.2021.2160p.mkv')
  await delay(800)
  assert.equal(requests.length, 0)
  await page.click('#add-posters > button')
  const cards = page.locator('#add-posters .poster-option')
  await cards.nth(1).waitFor()
  assert.equal(await cards.count(), 2)
  assert.equal(await page.inputValue('#add-poster'), '')
  assert.deepEqual(requests[0], { name: 'Проверка', lang: 'ru' })
  for (const width of [320, 390, 768, 1280]) {
    await page.setViewportSize({ width, height: 860 })
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth), width)
  }
  await page.selectOption('#add-posters select', 'en')
  await page.waitForFunction(() => document.querySelectorAll('#add-posters img').length === 2)
  assert.equal(requests.at(-1).lang, 'en')
  await cards.nth(1).click()
  assert.equal(await page.inputValue('#add-poster'), api + '/images/t/p/w300/show.png')
  await page.fill('#add-posters input', 'Ничего')
  await page.press('#add-posters input', 'Enter')
  await page.getByText('Нет постеров.', { exact: false }).waitFor()
  await page.fill('#add-posters input', 'Ошибка')
  await page.press('#add-posters input', 'Enter')
  await page.getByText('Не удалось получить постеры.', { exact: false }).waitFor()
  assert.ok(!(await page.textContent('#add-posters')).includes(key))
  await page.goto(address + '/#settings/app')
  await field('AutoSearch').check()
  await field('APIKey').fill(token)
  await save()
  await page.reload()
  await page.waitForSelector('#add-posters > button')
  const hash = '3210'.repeat(10)
  const magnet = 'magnet:?xt=urn:btih:' + hash
  const secret = '&tr=http://invalid.example/private-token'
  await page.fill('#add-link', magnet + secret)
  await delay(700)
  assert.equal(requests.length, 4)
  await page.fill('#add-link', magnet + '&dn=' + encodeURIComponent('Пример (2025) UHD') + secret)
  await page.waitForFunction(() => document.querySelector('#add-poster').value.endsWith('/images/t/p/w300/movie.jpg'))
  assert.deepEqual(requests.at(-1), { name: 'Пример', lang: 'ru' })
  await page.fill('#add-title', 'Медленный')
  await delay(820)
  await page.fill('#add-title', 'Итог')
  await page.getByText('Итог', { exact: true }).waitFor()
  await delay(2800)
  assert.equal(await cards.first().getAttribute('title'), 'Итог')
  await page.fill('#add-link', magnet)
  await page.fill('#add-title', 'Медленный')
  await page.click('#add-form [type=submit]')
  await page.waitForURL(address + '/#' + hash, { timeout: 2900 })
  await page.click('#toggle-edit')
  await page.fill('#edit-title', 'Сериал')
  await page.click('#edit-posters .poster-option:nth-child(2)')
  await page.click('#edit [type=submit]')
  await page.waitForSelector('#edit', { state: 'hidden' })
  const list = await request('/torrents', { action: 'summary' })
  assert.equal(list[0].poster, api + '/images/t/p/w300/show.png')
  assert.ok(!requests.some(r => r.name.includes('private-token') || r.name.includes(hash)))
  assert.ok(!log().includes(key) && !log().includes(token))
  assert.deepEqual(errors, [])
  console.log('OK', browser.browserType().name(), 'TMDB opt-in, credentials, manual and auto posters, fallback, cancellation, edit')
}

async function main() {
  const fake = createServer(serve)
  fake.listen(0, '127.0.0.1')
  await once(fake, 'listening')
  const api = 'http://127.0.0.1:' + fake.address().port
  try {
    for (const engine of [chromium, webkit]) {
      requests.length = 0
      const browser = await engine.launch()
      try {
        await withServer(['--allow-local-sources'], async server => {
          await server.request('/settings', {
            action: 'set',
            sets: { DisableDHT: true, DisablePEX: true, RetrackersMode: 0 },
          })
          await check(server, browser, api)
        })
      } finally {
        await browser.close()
      }
    }
  } finally {
    fake.close()
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
