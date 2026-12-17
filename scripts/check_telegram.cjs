// No Telegram account, network credentials or external endpoints are used.
'use strict'

const assert = require('node:assert/strict')
const { createHash } = require('node:crypto')
const { once } = require('node:events')
const { writeFileSync } = require('node:fs')
const { createServer } = require('node:http')
const { join } = require('node:path')
const { setTimeout: delay } = require('node:timers/promises')
const { deflateRawSync } = require('node:zlib')
const { withServer } = require('./test_server.cjs')

const token = '123456:mock-local-api'
const prefix = '/bot' + token + '/'
const sha1 = data => createHash('sha1').update(data).digest()
const info = Buffer.concat([
  Buffer.from('d6:lengthi12e4:name11:Fixture.mkv12:piece lengthi16384e6:pieces20:'),
  sha1('hello world!'),
  Buffer.from('e'),
])
const hash = sha1(info).toString('hex')
const file = Buffer.concat([Buffer.from('d4:info'), info, Buffer.from('e')])
const other = 'fedc'.repeat(10)
const results = [{ Title: 'Тест фильма', Hash: other, Name: 'Тест фильма' }]
const updates = []
const messages = []
const files = []
const callbacks = []
let offset = 0

async function serve(req, res) {
  const chunks = []
  for await (const chunk of req) chunks.push(chunk)
  const raw = Buffer.concat(chunks)
  if (req.url === '/file/bot' + token + '/documents/data.torrent') {
    res.end(file)
    return
  }
  assert.ok(req.url.startsWith(prefix))
  const method = req.url.slice(prefix.length)
  const data = method === 'sendDocument' ? raw : JSON.parse(raw)
  let result = true
  switch (method) {
    case 'getUpdates':
      assert.ok(data.offset >= offset)
      offset = data.offset
      result = updates.filter(u => u.update_id >= data.offset).slice(0, data.limit)
      break
    case 'getFile':
      result = { file_path: 'documents/data.torrent' }
      break
    case 'sendDocument':
      files.push(raw.toString())
      break
    case 'sendMessage':
      assert.equal(data.chat_id, 23)
      assert.equal(data.link_preview_options.is_disabled, true)
      assert.ok(!JSON.stringify(data).includes(token))
      messages.push(data)
      break
    case 'answerCallbackQuery':
      callbacks.push(data.callback_query_id)
      break
    default:
      assert.fail('Unexpected Bot API method ' + method)
  }
  res.end(JSON.stringify({ ok: true, result }))
}

function enqueue(input, user = 23, type = 'private') {
  const update = { update_id: updates.length + 1 }
  const message = {
    from: { id: user, is_bot: false },
    chat: { id: user, type },
    date: Math.floor(Date.now() / 1000),
  }
  if (input.callback_data) {
    update.callback_query = {
      id: String(update.update_id),
      from: message.from,
      message: { chat: message.chat },
      data: input.callback_data,
    }
  } else {
    update.message = { ...message, ...(typeof input === 'string' ? { text: input } : input) }
  }
  updates.push(update)
}

async function ask(input) {
  const count = messages.length
  enqueue(input)
  for (let i = 0; i < 180 && messages.length === count; i++) await delay(50)
  assert.equal(messages.length, count + 1, 'Expected one reply to ' + JSON.stringify(input))
  return messages.at(-1)
}

function button(reply, text) {
  const found = reply.reply_markup?.inline_keyboard.flat().find(b => b.text.includes(text))
  assert.ok(found, 'Missing button ' + text + ' on ' + reply.text)
  assert.match(found.callback_data, /^[a-f0-9]{32}$/)
  return found
}

async function test({ request, child, log }) {
  const list = () => request('/torrents', { action: 'summary' })
  const settings = () => request('/settings', { action: 'get' })
  await request('/settings', {
    action: 'set',
    sets: {
      DisableDHT: true,
      DisablePEX: true,
      EnableRutorSearch: true,
      RetrackersMode: 0,
    },
  })
  const server = await request('/version')
  assert.ok(server.telegram)
  enqueue('/add ' + other, 76)
  enqueue('/add ' + other, 46)
  enqueue('/add ' + other, 23, 'group')
  enqueue({ text: '/add ' + other, date: 1 })
  enqueue({ text: '/add ' + other, forward_origin: { type: 'user' } })
  assert.match((await ask('/start')).text, /ID 23/)
  assert.equal((await list()).length, 0)
  const added = await ask({ document: { file_id: 'doc', file_name: 'Local.torrent', file_size: file.length } })
  assert.ok(added.text.includes(hash))
  assert.equal((await list())[0].hash, hash)
  const page = await ask(button(added, 'Файлы'))
  const stream = await ask(button(page, 'Fixture.mkv'))
  assert.ok(stream.text.includes('http://127.0.0.1:8123/play/' + hash + '/1'))
  assert.match((await ask('/cache 1')).text, /Кэш свободен/)
  assert.match((await ask('/m3u 1')).text, /playlist\?hash=/)
  const stats = await ask('/stats')
  assert.equal(stats.text.split('\n')[0], 'CrabServer ' + server.version)
  const prompt = await ask('/preset cache 128 preload 35')
  assert.equal((await settings()).CacheSize, 64 * 1024 * 1024)
  await ask(button(prompt, 'Подтвердить'))
  assert.equal((await settings()).PreloadCache, 35)
  assert.equal((await settings()).CacheSize, 128 * 1024 * 1024)

  const deletion = await ask('/remove 1')
  await ask(button(deletion, 'Отмена'))
  assert.match((await ask(button(deletion, 'Подтвердить'))).text, /устарела/)
  assert.equal((await list()).length, 1)
  const clear = await ask('/clear')
  await ask('/set 1 Локальный тест')
  assert.match((await ask(button(clear, 'Подтвердить'))).text, /изменилась/)
  assert.equal((await list())[0].title, 'Локальный тест')
  const result = await ask('/search Тест')
  assert.ok(result.text.includes('Тест фильма'))
  await ask(button(result, 'Добавить 1'))
  assert.ok((await list()).some(item => item.hash === other))
  const remove = await ask('/remove ' + other)
  await ask(button(remove, 'Подтвердить'))
  assert.equal((await list()).length, 1)
  const exportPrompt = await ask('/export')
  enqueue(button(exportPrompt, 'Подтвердить'))
  for (let i = 0; i < 90 && !files.length; i++) await delay(50)
  assert.equal(files.length, 1)
  assert.ok(files[0].includes('magnet:?xt=urn:btih:' + hash))
  assert.ok(!files[0].includes('&tr='))
  assert.match((await ask('/lang EN')).text, /Select a number/)
  assert.match((await ask('/list')).text, /Torrents/)
  const shutdown = await ask('/shutdown')
  const exited = once(child, 'exit')
  await ask(button(shutdown, 'Confirm'))
  assert.equal((await exited)[0], 0)
  assert.ok(!log().includes(token))
  assert.ok(callbacks.length >= 10)
  console.log('OK isolated Bot API, ACL,', messages.length, 'replies,', callbacks.length, 'callbacks, real local DB and shutdown')
}

async function main() {
  const fake = createServer((req, res) => {
    serve(req, res).catch(error => {
      process.exitCode = 1
      console.error(error)
      res.writeHead(400).end()
    })
  })
  fake.listen(0, '127.0.0.1')
  await once(fake, 'listening')
  try {
    await withServer(['--allow-local-sources'], test, {
      env: { CRAB_TELEGRAM_TOKEN: token },
      prepare(directory) {
        const config = {
          HostTG: 'http://127.0.0.1:' + fake.address().port,
          HostWeb: 'http://127.0.0.1:8123',
          WhiteIds: [23, 46],
          BlackIds: [46],
        }
        writeFileSync(join(directory, 'tg.cfg'), JSON.stringify(config))
        writeFileSync(join(directory, 'rutor.ls'), deflateRawSync(JSON.stringify(results)))
      },
    })
  } finally {
    fake.close()
  }
}

main().catch(error => {
  console.error(error)
  process.exitCode = 1
})
