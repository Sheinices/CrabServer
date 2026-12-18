// Check the local OpenAPI reference and make sure viewing it never runs a command.
'use strict'

const assert = require('node:assert/strict')
const { writeFileSync } = require('node:fs')
const { join } = require('node:path')
const SwaggerParser = require('@apidevtools/swagger-parser')
const { chromium, webkit } = require('playwright')
const { withServer } = require('./test_server.cjs')

async function inspect(engine, address, count) {
  const browser = await engine.launch()
  try {
    const context = await browser.newContext()
    const unexpected = []
    const errors = []
    context.on('page', page => {
      page.on('pageerror', error => errors.push(error.message))
    })
    await context.route('**/*', route => {
      const request = route.request()
      const url = new URL(request.url())
      if (url.origin !== address || url.pathname === '/shutdown') {
        unexpected.push(request.url())
        return route.abort()
      }
      return route.continue()
    })
    const panel = await context.newPage()
    await panel.goto(address + '/#about')
    const opened = context.waitForEvent('page')
    await panel.locator('a[href="/swagger/"]').click()
    const page = await opened
    page.setDefaultTimeout(10000)
    await page.locator('.swagger-ui .opblock').first().waitFor()
    assert.equal(await page.locator('.opblock').count(), count)
    assert.equal(await page.locator('.errors-wrapper:visible').count(), 0)
    await page.locator('.opblock-summary').filter({ hasText: '/torrents' }).first().click()
    await page.locator('.opblock-body').first().waitFor()
    assert.equal(await page.locator('.try-out, .execute').count(), 0)
    const filter = page.locator('.operation-filter-input')
    await filter.fill('Плеер')
    await page.waitForFunction(() => !document.querySelector('.opblock-summary-path[data-path="/shutdown"]'))
    assert.ok(await page.locator('.opblock').count() > 0)
    await filter.fill('')
    for (const width of [320, 390, 1280]) {
      await page.setViewportSize({ width, height: 760 })
      const overflow = await page.evaluate(() => document.documentElement.scrollWidth - innerWidth)
      assert.ok(overflow <= 1, engine.name() + ' overflow at ' + width + 'px by ' + overflow)
    }
    assert.deepEqual(errors, [])
    assert.deepEqual(unexpected, [])
    console.log(engine.name(), 'local UI, filter, read-only, narrow screens OK')
  } finally {
    await browser.close()
  }
}

async function inspectProtected(args) {
  const account = { owner: 'local-test-password' }
  await withServer([...args, '--httpauth'], async ({ address }) => {
    const basic = Buffer.from('owner:' + account.owner).toString('base64')
    const reply = await fetch(address + '/openapi.json', {
      headers: { Authorization: 'Basic ' + basic },
    })
    assert.equal(reply.status, 200)
    const schema = await SwaggerParser.validate(await reply.json())
    const login = schema.paths['/auth/login'].post
    assert.deepEqual(login.security, [])
    const result = login.responses['200'].content['application/json'].schema
    assert.deepEqual(result.oneOf.map(item => item.required), [['role'], ['second_factor']])
    for (const method of ['get', 'post']) {
      const access = schema.paths['/security'][method].security
      assert.deepEqual(access, [{ basicAuth: [] }, { panelSession: [] }])
    }
    console.log('Protected OpenAPI, sign-in challenge and admin access OK')
  }, {
    prepare(folder) {
      writeFileSync(join(folder, 'accs.db'), JSON.stringify(account), { mode: 0o600 })
    },
  })
}

async function main() {
  const worker = process.env.CRAB_TEST_GST_WORKER
  const args = ['--offline', '--webdav', '--msx']
  if (worker) args.push('--gst', '--gst-worker', worker)
  await inspectProtected(args)
  await withServer(args, async ({ address, request }) => {
    const schema = await SwaggerParser.validate(await request('/openapi.json'))
    assert.equal(Boolean(schema.paths['/gst/echo']), Boolean(worker))
    const count = Object.values(schema.paths).reduce((sum, item) => sum + Object.keys(item).length, 0)
    console.log('OpenAPI', schema.openapi, 'validated', count, 'operations')
    for (const engine of [chromium, webkit]) await inspect(engine, address, count)
  })
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
