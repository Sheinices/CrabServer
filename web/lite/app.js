'use strict'

const byId = id => document.getElementById(id)
const mib = 1024 * 1024
const units = ['Б', 'КиБ', 'МиБ', 'ГиБ', 'ТиБ']
const states = ['', 'Поиск пиров', 'Предзагрузка', 'Активна', 'Остановлена', 'Сохранена']
const formatter = new Intl.NumberFormat('ru', { maximumFractionDigits: 1 })

let timer
let busy = false
let expanded = null
let signedIn = false

function size(bytes) {
  let index = 0
  while (bytes >= 1024 && index < units.length - 1) {
    bytes /= 1024
    index += 1
  }
  return formatter.format(bytes) + ' ' + units[index]
}

function element(tag, text, className) {
  const node = document.createElement(tag)
  if (text) node.textContent = text
  if (className) node.className = className
  return node
}

function message(text) {
  byId('message').textContent = text
  byId('message').hidden = !text
}

async function request(path, data) {
  const options = { cache: 'no-store' }
  if (data) {
    options.method = 'POST'
    if (data instanceof FormData) {
      options.body = data
    } else {
      options.headers = { 'Content-Type': 'application/json' }
      options.body = JSON.stringify(data)
    }
  }

  const response = await fetch(path, options)
  if (response.status === 401) {
    location.replace('/login')
    throw new Error('Войдите снова.')
  }
  const text = await response.text()
  if (!response.ok) {
    if (response.status === 503) {
      throw new Error('Сервер занят. Освободите кэш другой раздачи и повторите попытку.')
    }
    if (response.status === 413) throw new Error('Выберите один файл .torrent до 1 МиБ.')
    let detail
    try {
      detail = JSON.parse(text).error
    } catch {
      detail = text
    }
    throw new Error(detail || 'Ошибка HTTP ' + response.status)
  }
  return text ? JSON.parse(text) : null
}

function torrent(action, hash) {
  return request('/torrents', { action, hash })
}

function updateHealth(info) {
  const used = info.cache_bytes / mib
  byId('cache').max = info.memory_mib
  byId('cache').value = used
  byId('amount').textContent = formatter.format(used) + ' / ' + info.memory_mib + ' МиБ'
  byId('readers').textContent = info.active_readers + ' / ' + info.max_readers
  byId('status').dataset.online = String(info.enabled)
  byId('status').textContent = info.enabled ? 'Сервер работает' : 'Сервер выключен'
  signedIn = Boolean(info.account)
  byId('account').textContent = info.account || 'Только просмотр'
  byId('logout').textContent = signedIn ? 'Выйти' : 'Войти'
  byId('add').hidden = info.role === 'viewer'
  byId('empty').querySelector('p').hidden = info.role === 'viewer'
  address.value = info.lan_guest_players ? location.origin.replace(/^https:/, 'http:') : location.origin
  byId('version').textContent = 'CrabServer Lite ' + info.version + ' · OpenWrt'
  const protocol = location.protocol === 'https:' ? 'HTTPS' : 'HTTP'
  byId('transport').textContent = protocol + ' · TCP · до ' + info.connections_limit + ' пиров'
}

function action(label, task, className) {
  const button = element('button', label, className)
  button.type = 'button'
  button.onclick = () => execute(task, button)
  return button
}

function fileList(item) {
  const list = element('div', null, 'files')
  for (const file of item.file_stats) {
    const row = element('div', null, 'file')
    const link = element('a', file.path)
    link.href = '/play/' + encodeURIComponent(item.hash) + '/' + file.id
    link.target = '_blank'
    link.rel = 'noopener noreferrer'
    row.append(link, element('span', size(file.length)))
    list.append(row)
  }
  return list
}

function render(item, server) {
  const row = element('article')
  const summary = element('div', null, 'summary')
  const title = item.title || item.name || item.hash
  const info = element('div')
  const details = [states[item.stat] || item.stat_string]
  if (item.torrent_size) details.push(size(item.torrent_size))
  if (item.download_speed) details.push(size(item.download_speed) + '/с')
  if (item.error) details.push(item.error)
  info.append(element('h2', title), element('p', details.join(' · '), 'meta'))

  const actions = element('div', null, 'actions')
  const open = expanded?.hash === item.hash
  const toggle = action(open ? 'Скрыть' : 'Файлы', async () => {
    expanded = open ? null : await torrent('get', item.hash)
  })
  toggle.setAttribute('aria-expanded', String(open))
  actions.append(toggle)
  if (item.stat !== 5 && server.role !== 'viewer') {
    actions.append(action('Сбросить кэш', async () => {
      await torrent('drop', item.hash)
      if (open) expanded = null
    }, 'quiet'))
  }
  if (server.admin) {
    actions.append(action('Удалить', async () => {
      if (!confirm('Удалить «' + title + '» из библиотеки?')) return
      await torrent('rem', item.hash)
      if (open) expanded = null
    }, 'quiet remove'))
  }
  summary.append(info, actions)
  row.append(summary)
  const capacity = server.memory_mib * mib
  const partial = item.torrent_size > capacity
  if (open && partial && item.piece_length > capacity) {
    const piece = size(item.piece_length)
    const limit = size(capacity)
    row.append(element('p', `Размер куска ${piece} превышает кэш ${limit}. Выберите другую раздачу.`, 'warning'))
  } else if (open && expanded.file_stats) {
    if (partial && item.piece_length * 2 > capacity && server.max_readers > 1) {
      row.append(element('p', 'В кэш помещается один кусок. Чтения этой раздачи идут по очереди.', 'meta'))
    }
    row.append(fileList(expanded))
  } else if (open && item.stat === 1) {
    row.append(element('p', 'Получаем список файлов от пиров…', 'meta'))
  }
  return row
}

async function refresh() {
  const info = await request('/version')
  updateHealth(info)
  const items = await torrent('summary')
  const selected = items.find(item => item.hash === expanded?.hash)
  if (!selected || selected.stat === 5 || selected.stat === 4) {
    expanded = null
  } else if (!expanded.file_stats && selected.stat !== 1) {
    expanded = await torrent('get', selected.hash)
  }
  byId('count').textContent = String(items.length)
  byId('empty').hidden = items.length > 0
  byId('items').replaceChildren(...items.map(item => render(item, info)))
}

function schedule() {
  clearTimeout(timer)
  if (document.hidden || busy) return
  const waiting = expanded && !expanded.file_stats
  timer = setTimeout(async () => {
    if (busy || document.hidden) return
    try {
      if (waiting) {
        await execute(refresh)
      } else {
        updateHealth(await request('/version'))
      }
    } catch {
      byId('status').textContent = 'Нет связи'
      byId('status').dataset.online = 'false'
    } finally {
      schedule()
    }
  }, waiting ? 3000 : 15000)
}

async function execute(task, button) {
  if (busy) return
  clearTimeout(timer)
  busy = true
  if (button) button.disabled = true
  message('')
  try {
    await task()
    if (task !== refresh) await refresh()
  } catch (error) {
    message(error.message || 'Не удалось выполнить запрос.')
  } finally {
    busy = false
    if (button) button.disabled = false
    schedule()
  }
}

const address = byId('address')
const copy = byId('copy')
let copyTimer

address.onclick = () => address.select()
copy.onclick = async () => {
  clearTimeout(copyTimer)
  let copied = false
  try {
    if (navigator.clipboard) {
      await navigator.clipboard.writeText(address.value)
      copied = true
    } else {
      address.select()
      copied = document.execCommand('copy')
    }
  } catch {
    // The browser may block access to the clipboard.
  }
  if (!copied) address.select()
  copy.textContent = copied ? 'Скопировано' : 'Адрес выделен'
  copyTimer = setTimeout(() => {
    copy.textContent = 'Скопировать'
  }, 2500)
}

byId('add').onsubmit = event => {
  event.preventDefault()
  const link = byId('link').value.trim()
  if (!link) return
  execute(async () => {
    expanded = await request('/torrents', { action: 'add', link, save_to_db: true })
    byId('link').value = ''
  }, byId('submit'))
}

byId('upload').onclick = () => byId('file').click()
byId('file').onchange = event => {
  const file = event.target.files[0]
  event.target.value = ''
  if (!file) return
  execute(async () => {
    if (file.size > mib) throw new Error('Размер файла .torrent превышает 1 МиБ.')
    const data = new FormData()
    data.append('file', file)
    data.append('save_to_db', 'true')
    expanded = await request('/torrent/upload', data)
  }, byId('upload'))
}

byId('refresh').onclick = () => execute(refresh, byId('refresh'))
byId('logout').onclick = async () => {
  try {
    if (signedIn) await request('/auth/logout', {})
    location.replace('/login')
  } catch (error) {
    message(error.message)
  }
}
document.addEventListener('visibilitychange', schedule)
execute(refresh)
