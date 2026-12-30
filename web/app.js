'use strict'

const $ = id => document.getElementById(id)
const mib = 1024 * 1024
const units = [tr('Б'), tr('КиБ'), tr('МиБ'), tr('ГиБ'), tr('ТиБ')]
const stateNames = [
  tr('Ожидание'),
  tr('Получение метаданных'),
  tr('Предзагрузка'),
  tr('Готово'),
  tr('Остановлена'),
  tr('В библиотеке'),
]
const categories = {
  '': { label: tr('Все торренты'), icon: 'layers' },
  movie: { label: tr('Фильмы'), icon: 'film' },
  tv: { label: tr('Сериалы'), icon: 'tv' },
  music: { label: tr('Музыка'), icon: 'music' },
  other: { label: tr('Другое'), icon: 'folder' },
  uncategorized: { label: tr('Без категорий'), icon: 'tag' },
}

let server
let settings
let items = []
let loadedOnce = false
let current
let viewed = new Map()
let maxFiles = 100
let stateFilter = 'all'
let lastLibraryRoute = ''
let pendingEdit = false
let toastTimer
let refreshTimer
let generation = 0
let routeState = { view: 'library', category: '', hash: '' }

/* Formatting & DOM helpers */

function bytes(size) {
  const value = Math.max(0, Number(size) || 0)
  const scale = value > 0 ? Math.min(units.length - 1, Math.floor(Math.log(value) / Math.log(1024))) : 0
  return (value / Math.pow(1024, scale)).toLocaleString(panelLocale, { maximumFractionDigits: 1 }) + ' ' + units[scale]
}

function title(item) {
  return item.title || item.name || item.hash
}

function isActive(item) {
  return item && item.stat !== 5
}

function categoryOf(item) {
  return item.category || 'uncategorized'
}

function categoryLabel(cat) {
  if (!cat) return ''
  return categories[cat] ? categories[cat].label : cat
}

function categoryIcon(cat) {
  return (categories[cat] || categories.uncategorized).icon
}

function safePosterUrl(value) {
  if (!value || typeof value !== 'string') return ''
  const trimmed = value.trim()
  if (/^https?:\/\//i.test(trimmed) || trimmed.startsWith('/')) return trimmed
  return ''
}

function node(tag, className, content) {
  const element = document.createElement(tag)
  if (className) element.className = className
  if (content !== undefined && content !== null) element.textContent = content
  return element
}

function icon(id) {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
  const use = document.createElementNS(svg.namespaceURI, 'use')
  use.setAttribute('href', '#ic-' + id)
  svg.append(use)
  svg.setAttribute('aria-hidden', 'true')
  return svg
}

function renderPoster(container, posterUrl, category) {
  const safe = safePosterUrl(posterUrl)
  const key = safe + '|' + (category || '')
  if (container.dataset.posterKey === key) return
  container.dataset.posterKey = key
  container.replaceChildren()
  if (!safe) {
    container.append(icon(categoryIcon(category)))
    return
  }
  const img = document.createElement('img')
  img.src = safe
  img.alt = ''
  img.loading = 'lazy'
  img.referrerPolicy = 'no-referrer'
  img.onerror = () => {
    container.replaceChildren(icon(categoryIcon(category)))
  }
  container.append(img)
}

function message(text) {
  const toast = $('toast')
  toast.textContent = text
  toast.hidden = false
  clearTimeout(toastTimer)
  toastTimer = setTimeout(() => {
    toast.hidden = true
  }, 2800)
}

function report(error) {
  const notice = $('notice')
  notice.textContent = (error && error.message) || tr('Ошибка соединения с сервером')
  notice.hidden = false
  notice.scrollIntoView({ block: 'nearest' })
}

function clearNotice() {
  $('notice').hidden = true
}

function action(handler) {
  return async event => {
    if (event) event.preventDefault()
    clearNotice()
    try {
      await handler(event)
    } catch (error) {
      report(error)
    }
  }
}

async function request(path, body, signal) {
  const options = { cache: 'no-store', signal, headers: { 'X-CrabServer-Panel': '1' } }
  if (body !== undefined) {
    options.method = 'POST'
    if (body instanceof FormData) {
      options.body = body
    } else {
      options.headers['Content-Type'] = 'application/json'
      options.body = JSON.stringify(body)
    }
  }
  const response = await fetch(path, options)
  if (response.status === 401 && path !== '/security' && !securityPanel.holdingSecret) {
    location.replace('/login' + (location.hash.startsWith('#settings') ? location.hash : ''))
    throw new Error(tr('Сеанс завершён'))
  }
  const data = await response.text()
  const json = (response.headers.get('content-type') || '').includes('application/json')
  const result = json && data ? JSON.parse(data) : data
  if (!response.ok) {
    const error = new Error((result && result.error) || data || response.statusText)
    error.status = response.status
    throw error
  }
  return result
}

async function copy(value, toastText = tr('Скопировано')) {
  try {
    await navigator.clipboard.writeText(value)
  } catch {
    const input = document.createElement('textarea')
    input.readOnly = true
    input.value = value
    document.body.append(input)
    input.select()
    const copied = document.execCommand('copy')
    input.remove()
    if (!copied) {
      window.prompt(tr('Скопируйте значение'), value)
      return
    }
  }
  message(toastText)
}

/* Custom Project-Styled Select Dropdowns */

const selectValueDesc = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'value')
const selectIndexDesc = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'selectedIndex')
const selectDisabledDesc = Object.getOwnPropertyDescriptor(HTMLSelectElement.prototype, 'disabled')
const elementHiddenDesc = Object.getOwnPropertyDescriptor(HTMLElement.prototype, 'hidden')

let activeSelect = null
let selectUid = 0

function closeActiveSelect(restoreFocus = false) {
  if (!activeSelect) return false
  const target = activeSelect
  target.close(restoreFocus)
  return true
}

function enhanceSelect(select) {
  if (!select || select.tagName !== 'SELECT' || select._cselect || select.multiple || select.size > 1) return

  const uid = ++selectUid
  const wrapper = node('div', 'cselect')
  const trigger = node('button', 'cselect-trigger')
  trigger.type = 'button'
  trigger.setAttribute('role', 'combobox')
  trigger.setAttribute('aria-haspopup', 'listbox')
  trigger.setAttribute('aria-expanded', 'false')
  trigger.setAttribute('aria-controls', 'cselect-menu-' + uid)

  const valueSpan = node('span', 'cselect-value')
  const chevron = icon('chevron')
  chevron.classList.add('cselect-chevron')
  trigger.append(valueSpan, chevron)

  const menu = node('div', 'cselect-menu')
  menu.id = 'cselect-menu-' + uid
  menu.setAttribute('role', 'listbox')
  menu.hidden = true

  const ariaLabel = select.getAttribute('aria-label')
  const ariaLabelledBy = select.getAttribute('aria-labelledby')
  const titleAttr = select.getAttribute('title')
  if (ariaLabel) {
    trigger.setAttribute('aria-label', ariaLabel)
    menu.setAttribute('aria-label', ariaLabel)
  }
  if (ariaLabelledBy) trigger.setAttribute('aria-labelledby', ariaLabelledBy)
  if (titleAttr) trigger.title = titleAttr

  let focusedIndex = -1
  let lastOptionsKey = ''
  let typeQuery = ''
  let typeTimer = null

  function isDisabled() {
    return Boolean(selectDisabledDesc.get.call(select))
  }

  function isHidden() {
    return Boolean(elementHiddenDesc.get.call(select))
  }

  function enabledIndices() {
    const indices = []
    for (let i = 0; i < select.options.length; i++) {
      const opt = select.options[i]
      if (!opt.disabled && !opt.hidden) indices.push(i)
    }
    return indices
  }

  function setFocused(index, scroll = true) {
    const items = menu.children
    if (focusedIndex >= 0 && items[focusedIndex]) {
      items[focusedIndex].classList.remove('is-focused')
    }
    focusedIndex = index
    if (focusedIndex >= 0 && items[focusedIndex]) {
      const el = items[focusedIndex]
      el.classList.add('is-focused')
      trigger.setAttribute('aria-activedescendant', el.id)
      if (scroll) el.scrollIntoView({ block: 'nearest' })
    } else {
      trigger.removeAttribute('aria-activedescendant')
    }
  }

  function buildOptions(force = false) {
    const opts = Array.from(select.options)
    const selectedIdx = selectIndexDesc.get.call(select)
    const key = opts.map(o => `${o.value}\u0001${o.textContent}\u0001${o.disabled ? 1 : 0}\u0001${o.hidden ? 1 : 0}`).join('\u0002')
    if (force || key !== lastOptionsKey) {
      lastOptionsKey = key
      menu.replaceChildren()
      opts.forEach((opt, index) => {
        const row = node('div', 'cselect-option')
        row.id = `cselect-opt-${uid}-${index}`
        row.setAttribute('role', 'option')
        row.dataset.index = String(index)
        row.hidden = opt.hidden
        if (opt.disabled) {
          row.classList.add('is-disabled')
          row.setAttribute('aria-disabled', 'true')
        }
        const label = node('span', 'cselect-option-label', opt.textContent)
        const check = icon('check')
        check.classList.add('cselect-check')
        row.append(label, check)
        row.addEventListener('pointerenter', () => {
          if (!opt.disabled) setFocused(index, false)
        })
        row.addEventListener('click', event => {
          event.preventDefault()
          event.stopPropagation()
          if (opt.disabled) return
          choose(index)
        })
        menu.append(row)
      })
    }
    Array.from(menu.children).forEach((row, index) => {
      const isSelected = index === selectedIdx
      row.classList.toggle('is-selected', isSelected)
      row.setAttribute('aria-selected', String(isSelected))
    })
  }

  function sync() {
    wrapper.hidden = isHidden()
    const disabled = isDisabled()
    trigger.disabled = disabled
    wrapper.classList.toggle('is-disabled', disabled)
    if (disabled && activeSelect === api) close(false)

    const idx = selectIndexDesc.get.call(select)
    const selected = select.options[idx] || select.options[0]
    valueSpan.textContent = selected ? selected.textContent : ''
    if (!menu.hidden) buildOptions()
  }

  function open() {
    if (isDisabled() || !select.options.length) return
    if (activeSelect && activeSelect !== api) activeSelect.close(false)
    buildOptions(true)
    menu.classList.remove('drop-up', 'align-right')
    menu.hidden = false
    wrapper.classList.add('is-open')
    trigger.setAttribute('aria-expanded', 'true')
    activeSelect = api

    const rect = trigger.getBoundingClientRect()
    const menuRect = menu.getBoundingClientRect()
    const spaceBelow = window.innerHeight - rect.bottom - 12
    const spaceAbove = rect.top - 12
    if (spaceBelow < Math.min(menuRect.height, 260) && spaceAbove > spaceBelow) {
      menu.classList.add('drop-up')
    }
    if (rect.left + menuRect.width > window.innerWidth - 12 && rect.right - menuRect.width >= 12) {
      menu.classList.add('align-right')
    }

    const currentIdx = selectIndexDesc.get.call(select)
    const valid = enabledIndices()
    const startIdx = valid.includes(currentIdx) ? currentIdx : (valid[0] ?? -1)
    setFocused(startIdx, true)
  }

  function close(restoreFocus = false) {
    if (menu.hidden) return
    menu.hidden = true
    wrapper.classList.remove('is-open')
    trigger.setAttribute('aria-expanded', 'false')
    trigger.removeAttribute('aria-activedescendant')
    focusedIndex = -1
    if (activeSelect === api) activeSelect = null
    if (restoreFocus) trigger.focus()
  }

  function choose(index) {
    const prev = selectIndexDesc.get.call(select)
    selectIndexDesc.set.call(select, index)
    sync()
    close(true)
    if (prev !== index) {
      select.dispatchEvent(new Event('input', { bubbles: true }))
      select.dispatchEvent(new Event('change', { bubbles: true }))
    }
  }

  function moveFocus(delta) {
    const valid = enabledIndices()
    if (!valid.length) return
    const pos = valid.indexOf(focusedIndex)
    const nextPos = pos === -1 ? (delta > 0 ? 0 : valid.length - 1) : (pos + delta + valid.length) % valid.length
    setFocused(valid[nextPos], true)
  }

  trigger.addEventListener('click', event => {
    event.preventDefault()
    event.stopPropagation()
    if (menu.hidden) open()
    else close(false)
  })

  trigger.addEventListener('keydown', event => {
    if (isDisabled()) return
    const openNow = !menu.hidden
    if (event.key === 'ArrowDown') {
      event.preventDefault()
      if (!openNow) open()
      else moveFocus(1)
    } else if (event.key === 'ArrowUp') {
      event.preventDefault()
      if (!openNow) open()
      else moveFocus(-1)
    } else if (event.key === 'Home' && openNow) {
      event.preventDefault()
      const valid = enabledIndices()
      if (valid.length) setFocused(valid[0], true)
    } else if (event.key === 'End' && openNow) {
      event.preventDefault()
      const valid = enabledIndices()
      if (valid.length) setFocused(valid[valid.length - 1], true)
    } else if (event.key === 'Enter' || event.key === ' ') {
      event.preventDefault()
      if (!openNow) open()
      else if (focusedIndex >= 0 && select.options[focusedIndex] && !select.options[focusedIndex].disabled) {
        choose(focusedIndex)
      } else {
        close(true)
      }
    } else if (event.key === 'Escape' && openNow) {
      event.preventDefault()
      event.stopPropagation()
      close(true)
    } else if (event.key === 'Tab' && openNow) {
      close(false)
    } else if (event.key.length === 1 && !event.ctrlKey && !event.metaKey && !event.altKey) {
      typeQuery += event.key.toLowerCase()
      clearTimeout(typeTimer)
      typeTimer = setTimeout(() => {
        typeQuery = ''
      }, 650)
      const valid = enabledIndices()
      const match = valid.find(i => select.options[i].textContent.trim().toLowerCase().startsWith(typeQuery))
      if (match !== undefined) {
        event.preventDefault()
        if (openNow) setFocused(match, true)
        else choose(match)
      }
    }
  })

  // Support <label for="id"> clicking the native hidden select
  select.addEventListener('click', event => {
    event.preventDefault()
    if (isDisabled()) return
    trigger.focus()
    if (menu.hidden) open()
    else close(false)
  })

  select.addEventListener('change', sync)
  select.addEventListener('input', sync)

  Object.defineProperty(select, 'value', {
    configurable: true,
    get() {
      return selectValueDesc.get.call(this)
    },
    set(val) {
      selectValueDesc.set.call(this, val)
      sync()
    },
  })
  Object.defineProperty(select, 'selectedIndex', {
    configurable: true,
    get() {
      return selectIndexDesc.get.call(this)
    },
    set(val) {
      selectIndexDesc.set.call(this, val)
      sync()
    },
  })
  Object.defineProperty(select, 'disabled', {
    configurable: true,
    get() {
      return selectDisabledDesc.get.call(this)
    },
    set(val) {
      selectDisabledDesc.set.call(this, val)
      sync()
    },
  })
  Object.defineProperty(select, 'hidden', {
    configurable: true,
    get() {
      return elementHiddenDesc.get.call(this)
    },
    set(val) {
      elementHiddenDesc.set.call(this, val)
      sync()
    },
  })
  select.focus = opts => trigger.focus(opts)

  const observer = new MutationObserver(() => sync())
  observer.observe(select, {
    childList: true,
    subtree: true,
    characterData: true,
    attributes: true,
    attributeFilter: ['disabled', 'hidden', 'label', 'selected'],
  })

  const api = { wrapper, trigger, menu, sync, open, close }
  select._cselect = api

  select.parentNode.insertBefore(wrapper, select)
  select.classList.add('cselect-native')
  select.tabIndex = -1
  select.setAttribute('aria-hidden', 'true')
  wrapper.append(trigger, select, menu)
  sync()
}

function enhanceSelectsIn(root) {
  if (!root || root.nodeType !== 1) return
  if (root.tagName === 'SELECT') enhanceSelect(root)
  for (const select of root.querySelectorAll('select')) enhanceSelect(select)
}

function initCustomSelects() {
  enhanceSelectsIn(document.body)
  const domObserver = new MutationObserver(mutations => {
    for (const mutation of mutations) {
      for (const added of mutation.addedNodes) enhanceSelectsIn(added)
    }
  })
  domObserver.observe(document.body, { childList: true, subtree: true })

  document.addEventListener('pointerdown', event => {
    if (activeSelect && !activeSelect.wrapper.contains(event.target)) {
      closeActiveSelect(false)
    }
  })
  window.addEventListener('resize', () => closeActiveSelect(false))
  document.addEventListener(
    'reset',
    event => {
      const target = event.target
      if (!target || target.nodeType !== 1) return
      requestAnimationFrame(() => {
        for (const select of target.querySelectorAll('select')) {
          if (select._cselect) select._cselect.sync()
        }
      })
    },
    true,
  )
}

/* Native confirmation dialog */

let confirmResolver = null

function ask({ heading, body, okLabel = tr('Подтвердить'), danger = false }) {
  const dialog = $('confirm-dialog')
  if (!dialog || typeof dialog.showModal !== 'function') {
    return Promise.resolve(window.confirm(body))
  }
  if (confirmResolver) confirmResolver(false)
  $('confirm-title').textContent = heading
  $('confirm-body').textContent = body
  const ok = $('confirm-ok')
  ok.textContent = okLabel
  ok.className = danger ? 'btn danger-btn' : 'btn primary'
  dialog.showModal()
  ok.focus()
  return new Promise(resolve => {
    confirmResolver = value => {
      confirmResolver = null
      if (dialog.open) dialog.close()
      resolve(value)
    }
  })
}

$('confirm-cancel').onclick = () => {
  if (confirmResolver) confirmResolver(false)
}
$('confirm-ok').onclick = () => {
  if (confirmResolver) confirmResolver(true)
}
$('confirm-dialog').addEventListener('cancel', event => {
  event.preventDefault()
  if (confirmResolver) confirmResolver(false)
})
$('confirm-dialog').addEventListener('click', event => {
  if (event.target === $('confirm-dialog') && confirmResolver) confirmResolver(false)
})

/* Theme switcher */

function applyTheme(theme) {
  const normalized = theme === 'light' ? 'light' : 'dark'
  document.documentElement.dataset.theme = normalized
  const use = $('theme-icon').querySelector('use')
  use.setAttribute('href', normalized === 'light' ? '#ic-moon' : '#ic-sun')
  const label = normalized === 'light' ? tr('Включить тёмную тему') : tr('Включить светлую тему')
  $('theme-toggle').title = label
  $('theme-toggle').setAttribute('aria-label', label)
  try {
    localStorage.setItem('crabserver-theme', normalized)
  } catch {}
}

$('theme-toggle').onclick = () => {
  const currentTheme = document.documentElement.dataset.theme === 'light' ? 'light' : 'dark'
  applyTheme(currentTheme === 'light' ? 'dark' : 'light')
}

try {
  applyTheme(localStorage.getItem('crabserver-theme') || 'dark')
} catch {
  applyTheme('dark')
}

/* Mobile Sidebar Drawer */

function setSidebarOpen(open) {
  $('sidebar').classList.toggle('open', open)
  $('backdrop').hidden = !open
  $('open-sidebar').setAttribute('aria-expanded', String(open))
}

$('open-sidebar').onclick = () => setSidebarOpen(true)
$('close-sidebar').onclick = () => setSidebarOpen(false)
$('backdrop').onclick = () => setSidebarOpen(false)

/* Routing */

function parseRoute() {
  const raw = location.hash.replace(/^#\/?/, '')
  if (!raw) return { view: 'library', category: '', hash: '' }
  if (raw.startsWith('cat/')) {
    const cat = raw.slice(4)
    if (cat in categories && cat !== '') return { view: 'library', category: cat, hash: '' }
    return { view: 'library', category: '', hash: '' }
  }
  if (raw === 'add') return { view: 'add', category: '', hash: '' }
  if (raw === 'search') return { view: 'search', category: '', hash: '' }
  if (raw === 'settings' || raw.startsWith('settings/')) {
    return { view: 'settings', category: '', hash: '' }
  }
  if (raw === 'about') return { view: 'about', category: '', hash: '' }
  const normalized = raw.startsWith('torrent/') ? raw.slice(8) : raw
  if (/^[a-f0-9]{40}$/i.test(normalized)) {
    return { view: 'detail', category: '', hash: normalized.toLowerCase() }
  }
  return { view: 'library', category: '', hash: '' }
}

function updateActiveNav() {
  for (const el of document.querySelectorAll('.sidebar .nav-item')) {
    el.removeAttribute('aria-current')
    el.classList.remove('active')
  }
  let target = null
  if (routeState.view === 'library') {
    target = document.querySelector(`.sidebar .nav-item[data-category="${routeState.category}"]`)
  } else if (routeState.view === 'add') {
    target = $('nav-add')
  } else if (routeState.view === 'search') {
    target = $('nav-search')
  } else if (routeState.view === 'settings') {
    target = $('nav-settings')
  } else if (routeState.view === 'about') {
    target = $('nav-about')
  }
  if (target) {
    target.setAttribute('aria-current', 'page')
    target.classList.add('active')
  }
}

function updateTopbarTitle(countText = '') {
  let heading = tr('Все торренты')
  if (routeState.view === 'library') {
    heading = (categories[routeState.category] || categories['']).label
  } else if (routeState.view === 'add') {
    heading = tr('Добавить торрент')
  } else if (routeState.view === 'search') {
    heading = tr('Поиск через Torznab')
  } else if (routeState.view === 'detail') {
    heading = current ? title(current) : tr('Торрент')
  } else if (routeState.view === 'settings') {
    heading = tr('Настройки')
  } else if (routeState.view === 'about') {
    heading = tr('О сервере')
  }
  $('view-title').textContent = heading
  $('view-title').title = heading
  $('view-count').textContent = countText
}

/* Server Status, Telemetry & Sidebar Counters */

function serverOrigin() {
  const local = ['127.0.0.1', 'localhost', '[::1]'].includes(location.hostname)
  const target = new URL(location.origin)
  const lan = (server.addresses || []).find(ip => !['127.0.0.1', '::1', '::', '0.0.0.0'].includes(ip))
  if (local && lan) target.hostname = lan.includes(':') ? '[' + lan + ']' : lan
  return { origin: target.origin, local, lan }
}

function updateTelemetry() {
  if (!server) return
  const enabled = server.enabled !== false
  $('version').textContent = 'v' + server.version

  const health = $('health')
  if (!enabled) {
    health.textContent = tr('Выключен')
    health.title = tr('Сервер выключен')
    health.className = 'status-pill paused'
  } else if (server.read_only) {
    health.textContent = tr('Чтение')
    health.title = tr('Только чтение')
    health.className = 'status-pill paused'
  } else {
    health.textContent = tr('В сети')
    health.title = tr('Сервер в сети')
    health.className = 'status-pill online'
  }

  $('paused-banner').hidden = enabled
  const canControl = server.admin && !server.read_only
  const guestViewer = server.role === 'viewer' && !server.session
  $('nav-login').hidden = !guestViewer
  $('nav-search').hidden = guestViewer
  $('nav-settings').hidden = guestViewer
  $('nav-logout').hidden = server.session !== 'browser'
  $('nav-drop-active').hidden = server.role === 'viewer'
  $('nav-add').hidden = server.role === 'viewer'
  $('nav-power').hidden = Boolean(server.role && !server.admin)
  $('banner-enable').hidden = !canControl

  const powerLabel = enabled ? tr('Выключить сервер') : tr('Включить сервер')
  $('power-label').textContent = powerLabel
  $('about-power-label').textContent = powerLabel
  $('nav-power').classList.toggle('is-off', !enabled)
  $('nav-power').disabled = !canControl
  $('nav-power').title = canControl ? powerLabel : tr('Требуются права администратора и режим записи')
  $('nav-shutdown').hidden = !canControl
  $('about-power').disabled = !canControl
  $('about-power').className = enabled ? 'btn' : 'btn primary'
  $('about-shutdown').hidden = !canControl

  const max = Math.max(1, (server.memory_mib || 256) * mib)
  $('usage-label').textContent = server.use_disk ? tr('Диск') : tr('Кэш')
  $('usage').textContent = server.use_disk
    ? bytes(server.cache_bytes)
    : bytes(server.cache_bytes) + ' / ' + bytes(max)
  $('memory').hidden = !!server.use_disk
  $('memory').value = Math.min(100, (100 * (server.cache_bytes || 0)) / max)

  const totalSpeed = items.reduce((sum, item) => sum + (item.download_speed || 0), 0)
  const totalPeers = items.reduce((sum, item) => sum + (item.active_peers || 0), 0)
  $('speed').textContent = bytes(totalSpeed) + tr('/с')
  const totalUpload = items.reduce((sum, item) => sum + (item.upload_speed || 0), 0)
  $('upload-stat').hidden = !totalUpload
  $('upload-speed').textContent = bytes(totalUpload) + tr('/с')
  $('peers').textContent = String(totalPeers)

  const counts = { '': items.length, movie: 0, tv: 0, music: 0, other: 0, uncategorized: 0 }
  let activeCount = 0
  for (const item of items) {
    if (isActive(item)) activeCount++
    const cat = categoryOf(item)
    if (cat in counts) counts[cat]++
  }
  for (const [key, value] of Object.entries(counts)) {
    const badge = document.querySelector(`[data-cat-count="${key}"]`)
    if (badge) badge.textContent = String(value)
  }
  $('active-count').textContent = String(activeCount)
  $('active-count').classList.toggle('has-active', activeCount > 0)
  $('filter-active-count').textContent = String(activeCount)
  $('nav-drop-active').disabled = activeCount === 0

  const addDisabled = server.read_only || !enabled
  $('nav-add').classList.toggle('disabled', addDisabled)
  updateAddAvailability()
  updateAbout()
}

function statusText(item) {
  if (item.error) return item.error
  const parts = [stateNames[item.stat] || tr('Неизвестно')]
  if (item.stat === 2 && item.preload_size) {
    parts.push(Math.round((item.preloaded_bytes * 100) / item.preload_size) + '%')
  }
  return parts.join(' · ')
}

function statusClass(item) {
  if (item.error) return 'danger'
  if (item.stat === 1 || item.stat === 2 || item.download_speed > 0) return 'busy'
  if (item.stat === 3) return 'ready'
  return ''
}

/* Library View */

function createTorrentCard(item) {
  const card = node('article', 'torrent-card')
  card.dataset.hash = item.hash

  const main = node('div', 'card-main')
  const poster = node('div', 'poster')
  const body = node('div', 'card-body')

  const top = node('div', 'card-top')
  const titleBtn = node('button', 'card-title')
  titleBtn.type = 'button'
  titleBtn.onclick = () => {
    location.hash = item.hash
  }
  const tempPill = node('span', 'pill warn-pill temp-pill', tr('Временная'))
  top.append(titleBtn, tempPill)

  const badges = node('div', 'card-badges')
  const statusLine = node('div', 'card-status')
  const catPill = node('span', 'pill cat-pill')
  badges.append(statusLine, catPill)

  const stats = node('div', 'card-stats')
  const progress = document.createElement('progress')
  progress.className = 'card-progress'
  progress.max = 100
  progress.value = 0
  progress.hidden = true

  body.append(top, badges, stats, progress)
  main.append(poster, body)

  const actions = node('div', 'card-actions')

  const openBtn = node('button', 'card-action primary-action')
  openBtn.type = 'button'
  openBtn.append(icon('files'), node('span', '', tr('Файлы')))
  openBtn.onclick = () => {
    location.hash = item.hash
  }

  const m3uLink = node('a', 'card-action m3u-action')
  m3uLink.href = '/playlist?hash=' + item.hash
  m3uLink.title = tr('Скачать плейлист M3U')
  m3uLink.append(icon('list'), node('span', '', 'M3U'))

  const magnetBtn = node('button', 'card-action')
  magnetBtn.type = 'button'
  magnetBtn.title = tr('Скопировать magnet-ссылку')
  magnetBtn.append(icon('copy'), node('span', '', 'Magnet'))
  magnetBtn.onclick = action(async () => {
    const result = await request('/torrents', { action: 'magnet', hash: item.hash })
    await copy(result.magnet, tr('Magnet скопирован'))
  })

  const spacer = node('span', 'spacer')

  const editBtn = node('button', 'card-action icon-only edit-action')
  editBtn.type = 'button'
  editBtn.title = tr('Изменить название, категорию или постер')
  editBtn.setAttribute('aria-label', tr('Изменить'))
  editBtn.append(icon('edit'))
  editBtn.onclick = () => {
    pendingEdit = true
    location.hash = item.hash
  }

  const stopBtn = node('button', 'card-action icon-only stop-action')
  stopBtn.type = 'button'
  stopBtn.title = tr('Остановить раздачу и освободить кэш')
  stopBtn.setAttribute('aria-label', tr('Остановить'))
  stopBtn.append(icon('stop-circle'))
  stopBtn.onclick = action(async () => {
    const currentItem = items.find(entry => entry.hash === item.hash)
    if (currentItem && !currentItem.saved) {
      const ok = await ask({
        heading: tr('Остановить временную раздачу?'),
        body: tr('Раздача не сохранена в библиотеке и исчезнет из списка после остановки.'),
        okLabel: tr('Остановить'),
        danger: true,
      })
      if (!ok) return
    }
    await request('/torrents', { action: 'drop', hash: item.hash })
    message(tr('Раздача остановлена'))
    await refresh()
  })

  const removeBtn = node('button', 'card-action icon-only danger-action remove-action')
  removeBtn.type = 'button'
  removeBtn.title = tr('Удалить торрент из библиотеки')
  removeBtn.setAttribute('aria-label', tr('Удалить'))
  removeBtn.append(icon('trash'))
  removeBtn.onclick = action(async () => {
    const currentItem = items.find(entry => entry.hash === item.hash) || item
    const ok = await ask({
      heading: tr('Удалить торрент?'),
      body: tr('Удалить «') + title(currentItem) + tr('» из библиотеки CrabServer?'),
      okLabel: tr('Удалить'),
      danger: true,
    })
    if (!ok) return
    await request('/torrents', { action: 'rem', hash: item.hash })
    message(tr('Торрент удалён'))
    await refresh()
  })

  actions.append(openBtn, m3uLink, magnetBtn, spacer, editBtn, stopBtn, removeBtn)
  card.append(main, actions)
  return card
}

function updateTorrentCard(card, item) {
  const active = isActive(item)
  card.classList.toggle('is-active', active && !item.error)
  card.classList.toggle('is-error', Boolean(item.error))

  renderPoster(card.querySelector('.poster'), item.poster, item.category)
  card.querySelector('.card-title').textContent = title(item)

  const catPill = card.querySelector('.cat-pill')
  const catText = categoryLabel(item.category)
  catPill.textContent = catText
  catPill.hidden = !catText

  card.querySelector('.temp-pill').hidden = Boolean(item.saved)

  const statusLine = card.querySelector('.card-status')
  statusLine.textContent = statusText(item)
  statusLine.className = 'card-status ' + statusClass(item)

  const stats = card.querySelector('.card-stats')
  stats.replaceChildren()
  if (item.torrent_size) stats.append(node('span', '', bytes(item.torrent_size)))
  if (item.active_peers || item.total_peers) {
    const peerLabel = item.connected_seeders
      ? tr('Пиров: ') + item.active_peers + tr(' (сидов ') + item.connected_seeders + ')'
      : tr('Пиров: ') + item.active_peers
    stats.append(node('span', '', peerLabel))
  }
  if (item.download_speed) {
    stats.append(node('span', 'stat-speed', '↓ ' + bytes(item.download_speed) + tr('/с')))
  }
  if (item.upload_speed) {
    stats.append(node('span', 'stat-speed', '↑ ' + bytes(item.upload_speed) + tr('/с')))
  }
  if (item.loaded_size) {
    stats.append(node('span', '', tr('Кэш: ') + bytes(item.loaded_size)))
  }

  const progress = card.querySelector('.card-progress')
  if (item.stat === 2 && item.preload_size > 0) {
    progress.hidden = false
    progress.value = Math.min(100, (100 * item.preloaded_bytes) / item.preload_size)
  } else if (active && item.loaded_size > 0 && item.torrent_size > 0) {
    progress.hidden = false
    progress.value = Math.min(100, (100 * item.loaded_size) / item.torrent_size)
  } else {
    progress.hidden = true
  }

  card.querySelector('.edit-action').hidden = Boolean(server && server.read_only)
  card.querySelector('.stop-action').hidden = !active || server?.role === 'viewer'
  card.querySelector('.remove-action').hidden = Boolean((server && server.read_only) || !item.saved)
}

function drawLibrary() {
  $('library-skeleton').hidden = loadedOnce
  if (!loadedOnce) return

  const search = $('search').value.trim().toLowerCase()
  const cat = routeState.category
  const sortMode = $('sort').value

  $('playlist').hidden = !items.length
  const playlistParams = new URLSearchParams()
  if (search) playlistParams.set('search', search)
  if (cat) playlistParams.set('category', cat)
  $('playlist').href = '/playlistall/all.m3u' + (playlistParams.toString() ? '?' + playlistParams : '')

  let filtered = items.filter(item => {
    if (cat && categoryOf(item) !== cat) return false
    if (stateFilter === 'active' && !isActive(item)) return false
    if (search) {
      const hay = (title(item) + ' ' + item.hash).toLowerCase()
      if (!hay.includes(search)) return false
    }
    return true
  })

  filtered = filtered.slice().sort((a, b) => {
    if (sortMode === 'title') return title(a).localeCompare(title(b), panelLocale)
    if (sortMode === 'size') return (b.torrent_size || 0) - (a.torrent_size || 0)
    if (sortMode === 'active') {
      const diff = Number(isActive(b)) - Number(isActive(a))
      if (diff !== 0) return diff
    }
    return (b.timestamp || 0) - (a.timestamp || 0)
  })

  updateTopbarTitle(filtered.length ? String(filtered.length) : '')

  const hasFilters = Boolean(search || cat || stateFilter !== 'all')
  const emptyBox = $('library-empty')
  emptyBox.hidden = filtered.length > 0
  if (!filtered.length) {
    if (!items.length) {
      $('empty-title').textContent = tr('Библиотека пуста')
      $('empty-desc').textContent =
        tr('Добавьте magnet-ссылку или файл .torrent. Можно начать просмотр в PRISMA, Lampa, VoKino и других приложениях.')
      $('empty-add').hidden = Boolean(server && server.read_only)
      $('empty-search').hidden = Boolean(server && server.read_only)
      $('empty-reset').hidden = true
    } else if (stateFilter === 'active') {
      $('empty-title').textContent = tr('Нет активных торрентов')
      $('empty-desc').textContent =
        tr('Сейчас ни одна раздача не загружается в память. Откройте любой торрент из библиотеки для воспроизведения.')
      $('empty-add').hidden = true
      $('empty-search').hidden = true
      $('empty-reset').hidden = false
    } else {
      $('empty-title').textContent = tr('Ничего не найдено')
      $('empty-desc').textContent = hasFilters
        ? tr('В выбранной категории или по этому запросу нет раздач.')
        : tr('Список пуст.')
      $('empty-add').hidden = Boolean(server && server.read_only)
      $('empty-search').hidden = true
      $('empty-reset').hidden = !hasFilters
    }
  }

  const rows = $('rows')
  const existing = new Map(Array.from(rows.children, card => [card.dataset.hash, card]))
  filtered.forEach((item, index) => {
    let card = existing.get(item.hash)
    if (!card) card = createTorrentCard(item)
    updateTorrentCard(card, item)
    if (rows.children[index] !== card) rows.insertBefore(card, rows.children[index] || null)
    existing.delete(item.hash)
  })
  existing.forEach(card => card.remove())
}

$('search').oninput = drawLibrary
$('sort').onchange = drawLibrary
for (const btn of document.querySelectorAll('[data-state-filter]')) {
  btn.onclick = () => {
    stateFilter = btn.dataset.stateFilter
    for (const item of document.querySelectorAll('[data-state-filter]')) {
      item.classList.toggle('active', item === btn)
    }
    drawLibrary()
  }
}
$('empty-reset').onclick = () => {
  $('search').value = ''
  stateFilter = 'all'
  for (const item of document.querySelectorAll('[data-state-filter]')) {
    item.classList.toggle('active', item.dataset.stateFilter === 'all')
  }
  if (routeState.category) location.hash = '#/'
  else drawLibrary()
}

/* Add Torrent View & File Upload */

function updateAddAvailability() {
  if (!server) return
  const disabled = Boolean(server.read_only || server.enabled === false)
  for (const el of $('add-form').elements) {
    if (el.tagName !== 'A') el.disabled = disabled
  }
  $('choose').disabled = disabled
}

async function fileReadFailed(file, error) {
  if (error.name === 'NotReadableError' || error.name === 'NotFoundError') return true
  if (!(error instanceof TypeError) && error.status !== 400) return false
  // An unreadable file can fail locally or arrive as an incomplete upload.
  // Never replay a POST when the server may already have accepted it.
  try {
    await file.slice(0, 1).arrayBuffer()
    return false
  } catch {
    return true
  }
}

async function addFiles(files) {
  if (!server || server.read_only) return
  if (server.enabled === false) {
    throw new Error(tr('Сервер выключен. Включите сервер, чтобы загрузить .torrent файлы.'))
  }
  if (!files.length) return
  const submit = $('add-form').querySelector('[type=submit]')
  submit.disabled = true
  $('choose').disabled = true
  try {
    const category = $('add-category').value
    const poster = files.length === 1 && posterPickers.add
      ? await posterPickers.add.forAddition(files[0].name)
      : $('add-poster').value.trim()
    const customTitle = files.length === 1 ? $('add-title').value.trim() : ''
    const save = String($('add-save').checked)
    const retry = []
    const skipped = []
    let lastHash = ''
    const upload = async (file, retrying = false) => {
      const body = new FormData()
      body.append('file', file)
      body.append('save', save)
      if (category) body.append('category', category)
      if (poster) body.append('poster', poster)
      if (customTitle) body.append('title', customTitle)
      try {
        const res = await request('/torrent/upload', body)
        if (res && res.hash) lastHash = res.hash
      } catch (error) {
        if (files.length === 1) throw error
        if (await fileReadFailed(file, error)) {
          if (!retrying) {
            retry.push(file)
            return
          }
        } else if (error.status !== 400 && error.status !== 413) {
          throw error
        }
        skipped.push(file.name)
      }
    }
    for (const file of files) {
      await upload(file)
    }
    for (const file of retry) {
      await upload(file, true)
    }
    if (skipped.length) {
      await refresh()
      const added = tr('Добавлено {count} из {total}')
        .replace('{count}', files.length - skipped.length)
        .replace('{total}', files.length)
      const names = skipped.slice(0, 3).join(', ') + (skipped.length > 3 ? '…' : '')
      throw new Error(added + '. ' + tr('Не удалось добавить ') + names)
    }
    $('add-title').value = ''
    $('add-poster').value = ''
    posterPickers.add?.reset()
    message(files.length === 1 ? tr('Торрент добавлен') : tr('Добавлено файлов: ') + files.length)
    await refresh()
    if (files.length === 1 && lastHash) location.hash = lastHash
    else location.hash = '#/'
  } finally {
    $('files').value = ''
    updateAddAvailability()
  }
}

$('choose').onclick = () => $('files').click()
$('files').onchange = action(() => addFiles(Array.from($('files').files)))

$('add-form').onsubmit = action(async () => {
  if (server && server.enabled === false) {
    throw new Error(tr('Сервер выключен. Сначала включите сервер.'))
  }
  const link = $('add-link').value.trim()
  if (!link) return $('add-link').focus()
  const submit = $('add-form').querySelector('[type=submit]')
  submit.disabled = true
  try {
    const payload = {
      action: 'add',
      link,
      save_to_db: $('add-save').checked,
    }
    const customTitle = $('add-title').value.trim()
    const category = $('add-category').value
    const poster = posterPickers.add
      ? await posterPickers.add.forAddition()
      : $('add-poster').value.trim()
    if (customTitle) payload.title = customTitle
    if (category) payload.category = category
    if (poster) payload.poster = poster
    const torrent = await request('/torrents', payload)
    $('add-link').value = ''
    $('add-title').value = ''
    $('add-poster').value = ''
    posterPickers.add?.reset()
    message(tr('Торрент добавлен'))
    location.hash = torrent.hash
  } finally {
    submit.disabled = false
  }
})

document.ondragover = event => {
  if (!server || server.read_only || server.enabled === false) return
  event.preventDefault()
  $('dropzone').classList.add('drag')
}
document.ondragleave = event => {
  if (!event.relatedTarget) $('dropzone').classList.remove('drag')
}
document.ondrop = action(async event => {
  $('dropzone').classList.remove('drag')
  const dropped = Array.from(event.dataTransfer.files || []).filter(file =>
    file.name.toLowerCase().endsWith('.torrent'),
  )
  if (!dropped.length) return
  await addFiles(dropped)
})

/* Torznab & RuTor Search View */

function drawSearchView() {
  if (!server) return
  const enabled = Boolean(server.torznab || server.rutor)
  $('search-disabled').hidden = enabled
  $('lookup').hidden = !enabled
  $('results').hidden = !enabled
  if (!enabled) return

  const catalog = $('catalog')
  for (const option of catalog.options) {
    option.disabled = !server[option.value]
  }
  if (!server[catalog.value]) {
    catalog.value = server.torznab ? 'torznab' : 'rutor'
  }
  catalog.hidden = !(server.torznab && server.rutor)
}

$('open-torznab-settings').onclick = () => {
  location.hash = 'settings/search'
}

$('lookup').onsubmit = action(async () => {
  const keyword = $('keyword').value.trim()
  if (!keyword) return $('keyword').focus()
  const submit = $('lookup').querySelector('[type=submit]')
  const path = $('catalog').value === 'torznab' ? '/torznab/search/' : '/search/'
  submit.disabled = true
  $('matches').textContent = tr('Идёт поиск…')
  $('results').replaceChildren()
  try {
    const results = await request(path + '?' + new URLSearchParams({ query: keyword }))
    $('matches').textContent = results.length ? tr('Найдено раздач: ') + results.length : tr('Совпадений нет')
    for (const result of results) {
      const row = node('div', 'result-row')
      const info = node('div', 'result-info')
      const name = result.Title || result.Name || result.Hash
      const link = result.Magnet || result.Link || result.Hash
      info.append(node('div', 'result-title', name))

      const meta = node('div', 'result-meta')
      if (result.Tracker) meta.append(node('span', 'pill', result.Tracker))
      if (result.Size) meta.append(node('span', '', result.Size))
      if (result.Seed !== undefined) meta.append(node('span', 'result-seeds', tr('Сидов: ') + result.Seed))
      if (result.Peer) meta.append(node('span', '', tr('Пиров: ') + result.Peer))
      if (result.CreateDate) {
        const parsed = Date.parse(result.CreateDate)
        if (!Number.isNaN(parsed)) {
          meta.append(node('span', '', new Date(parsed).toLocaleDateString(panelLocale)))
        }
      }
      info.append(meta)

      const addBtn = node('button', 'btn primary small-btn')
      addBtn.type = 'button'
      addBtn.append(icon('plus'), node('span', '', tr('Добавить')))
      addBtn.disabled = !link || Boolean(server && (server.read_only || server.enabled === false))
      addBtn.onclick = action(async () => {
        addBtn.disabled = true
        try {
          const category = $('lookup-category').value
          const torrent = await request('/torrents', {
            action: 'add',
            link,
            title: name,
            category,
            save_to_db: true,
          })
          message(tr('Торрент добавлен'))
          location.hash = torrent.hash
        } finally {
          addBtn.disabled = false
        }
      })

      row.append(info, addBtn)
      $('results').append(row)
    }
  } catch (error) {
    $('matches').textContent = tr('Не удалось выполнить поиск')
    throw error
  } finally {
    submit.disabled = false
  }
})

/* Torrent Detail & Built-in Player */

function streamUrl(file) {
  const name = encodeURIComponent(file.path.split('/').pop())
  return '/stream/' + name + '?link=' + current.hash + '&index=' + file.id + '&play'
}

function canPlay(file) {
  return /\.(mp4|mov|mkv|avi|m4v|mpg|mpeg|ts|m2ts|webm|ogg|ogv|oga|mp3|wav|flac|m4a|aac|opus)$/i.test(file.path)
}

function drawFiles() {
  const list = $('file-list')
  list.replaceChildren()
  const files = (current && current.file_stats) || []
  $('file-count').textContent = files.length ? String(files.length) : ''
  const playable = files.filter(canPlay)
  $('quick-play').hidden = !playable.length
  $('quick-play-label').textContent = playable.length === 1 ? tr('Смотреть') : tr('Выбрать файл')
  $('quick-play').onclick = action(() => {
    if (playable.length === 1) return play(playable[0], streamUrl(playable[0]))
    $('files-panel').scrollIntoView({ block: 'start' })
    const target = document.querySelector('#file-list .primary') || $('find-file')
    target.focus({ preventScroll: true })
  })
  $('find-file').hidden = files.length <= 8
  const query = $('find-file').value.trim().toLowerCase()
  const matching = files.filter(file => file.path.toLowerCase().includes(query))
  $('more').hidden = matching.length <= maxFiles

  if (!matching.length) {
    const text = files.length
      ? tr('Файлы по этому запросу не найдены')
      : current && current.error
        ? tr('Файлы недоступны')
        : tr('Получаю список файлов…')
    list.append(node('p', 'hint', text))
    return
  }

  for (const file of matching.slice(0, maxFiles)) {
    const row = node('div', 'file-row')
    const info = node('div', 'file-info')
    const displayPath = file.path.startsWith(current.name + '/')
      ? file.path.slice(current.name.length + 1)
      : file.path
    const watched = viewed.has(file.id)
    const sizeLine = node('small', watched ? 'watched' : '', bytes(file.length) + (watched ? tr(' · Просмотрено') : ''))
    info.append(node('strong', '', displayPath), sizeLine)

    const actions = node('div', 'file-actions')
    if (!server.read_only) {
      const markBtn = node('button', 'btn ghost small-btn')
      markBtn.type = 'button'
      markBtn.textContent = watched ? tr('Снять отметку') : tr('Просмотрено')
      markBtn.onclick = action(async () => {
        await request('/viewed', { action: watched ? 'rem' : 'set', hash: current.hash, file_index: file.id })
        if (watched) viewed.delete(file.id)
        else viewed.set(file.id, 0)
        drawFiles()
      })
      actions.append(markBtn)
    }

    const url = streamUrl(file)
    const copyBtn = node('button', 'btn icon-btn')
    copyBtn.type = 'button'
    copyBtn.title = tr('Скопировать ссылку на поток')
    copyBtn.setAttribute('aria-label', tr('Скопировать ссылку на поток'))
    copyBtn.append(icon('copy'))
    copyBtn.onclick = action(() => copy(location.origin + url, tr('Ссылка скопирована')))
    actions.append(copyBtn)

    if (canPlay(file)) {
      const playBtn = node('button', 'btn primary small-btn')
      playBtn.type = 'button'
      playBtn.append(icon('play'), node('span', '', tr('Смотреть')))
      playBtn.onclick = action(() => play(file, url))
      const external = externalPlayerLink(url)
      if (external) actions.append(external)
      actions.append(playBtn)
    } else {
      const dl = node('a', 'btn small-btn')
      dl.download = file.path.split('/').pop()
      dl.href = url
      dl.append(icon('download'), node('span', '', tr('Скачать')))
      actions.append(dl)
    }

    row.append(info, actions)
    list.append(row)
  }
}

function openEditForm() {
  if (!current || (server && server.read_only)) return
  const edit = $('edit')
  edit.hidden = false
  $('toggle-edit').setAttribute('aria-expanded', 'true')
  edit.elements.title.value = current.title || ''
  const select = edit.elements.category
  for (const option of Array.from(select.options)) {
    if (!Object.hasOwn(categories, option.value)) option.remove()
  }
  if (current.category && !Array.from(select.options).some(opt => opt.value === current.category)) {
    select.add(new Option(current.category, current.category))
  }
  select.value = current.category_auto ? '' : categoryOf(current)
  edit.elements.poster.value = current.poster || ''
  posterPickers.edit?.reset()
  posterPickers.edit?.schedule()
  edit.elements.title.focus()
}

function closeEditForm() {
  posterPickers.edit?.reset()
  $('edit').hidden = true
  $('toggle-edit').setAttribute('aria-expanded', 'false')
}

$('find-file').oninput = () => {
  maxFiles = 100
  drawFiles()
}
$('more').onclick = () => {
  maxFiles += 100
  drawFiles()
}
$('back').onclick = () => {
  location.hash = lastLibraryRoute ? '#' + lastLibraryRoute : '#/'
}
$('copy-hash').onclick = action(() => {
  if (current) return copy(current.hash, tr('Хеш скопирован'))
})
$('copy-magnet').onclick = action(async () => {
  const result = await request('/torrents', { action: 'magnet', hash: current.hash })
  await copy(result.magnet, tr('Magnet скопирован'))
})
$('toggle-edit').onclick = () => {
  if ($('edit').hidden) openEditForm()
  else closeEditForm()
}
$('cancel-edit').onclick = closeEditForm
$('edit').onsubmit = action(async () => {
  const fields = Object.fromEntries(new FormData($('edit')))
  await request('/torrents', { action: 'set', hash: current.hash, ...fields })
  closeEditForm()
  message(tr('Изменения сохранены'))
  await refresh()
})
$('drop').onclick = action(async () => {
  if (!current.saved) {
    const ok = await ask({
      heading: tr('Остановить временную раздачу?'),
      body: tr('Остановить и убрать временную раздачу из списка?'),
      okLabel: tr('Остановить'),
      danger: true,
    })
    if (!ok) return
  }
  await request('/torrents', { action: 'drop', hash: current.hash })
  message(tr('Раздача остановлена'))
  location.hash = lastLibraryRoute ? '#' + lastLibraryRoute : '#/'
})
$('remove').onclick = action(async () => {
  const ok = await ask({
    heading: tr('Удалить торрент?'),
    body: tr('Удалить «') + title(current) + tr('» из библиотеки?'),
    okLabel: tr('Удалить'),
    danger: true,
  })
  if (!ok) return
  await request('/torrents', { action: 'rem', hash: current.hash })
  message(tr('Торрент удалён'))
  location.hash = lastLibraryRoute ? '#' + lastLibraryRoute : '#/'
})

async function drawDetail(hash, id) {
  const item = items.find(row => row.hash === hash)
  if (!item) {
    message(tr('Этой раздачи уже нет в библиотеке'))
    location.hash = '#/'
    return
  }

  const enabled = server.enabled !== false
  $('detail-paused').hidden = enabled
  $('files-panel').hidden = !enabled
  $('detail-enable').hidden = !(server.admin && !server.read_only)

  if (!enabled) {
    $('quick-play').hidden = true
    current = { ...item }
  } else if (!current || !current.file_stats) {
    const [torrent, history] = await Promise.all([
      request('/torrents', { action: 'get', hash }),
      request('/viewed', { action: 'list', hash }),
    ])
    if (generation !== id) return
    current = torrent
    viewed = new Map(history.map(entry => [entry.file_index, entry.timecode]))
    drawFiles()
  } else {
    Object.assign(current, item)
  }

  renderPoster($('detail-poster'), current.poster, current.category)
  $('name').textContent = title(current)
  updateTopbarTitle('')

  const catText = categoryLabel(current.category)
  $('detail-category').textContent = catText
  $('detail-category').hidden = !catText
  $('detail-temp').hidden = Boolean(current.saved)
  $('detail-hash').textContent = current.hash

  const metaParts = [statusText(current)]
  if (current.torrent_size) metaParts.push(bytes(current.torrent_size))
  if (current.file_stats) metaParts.push(tr('Файлов ') + current.file_stats.length)
  $('state').textContent = metaParts.join(' · ')

  const progress = $('detail-progress')
  if (current.stat === 2 && current.preload_size > 0) {
    progress.hidden = false
    progress.value = Math.min(100, (100 * current.preloaded_bytes) / current.preload_size)
  } else {
    progress.hidden = true
  }

  if (player && player.hash === current.hash && (!player.ready || player.waiting)) playerStatus(player)
  if (enabled && isActive(current) && !current.error) transferStats.update(current, id)
  else transferStats.reset()

  $('toggle-edit').hidden = Boolean(server.read_only)
  $('drop').hidden = !isActive(current) || server.role === 'viewer'
  $('remove').hidden = Boolean(server.read_only || !current.saved)
  $('single').href = '/playlist?hash=' + hash

  if (pendingEdit) {
    pendingEdit = false
    openEditForm()
  }
}

/* About Server View */

function updateAbout() {
  if (!server) return
  const enabled = server.enabled !== false
  $('about-name').textContent = server.friendly_name || server.name || 'CrabServer'
  $('about-sub').textContent = tr('Версия ') + server.version + ' · Rust · ' + server.engine

  const aboutState = $('about-state')
  if (!enabled) {
    aboutState.textContent = tr('Сервер выключен')
    aboutState.className = 'status-pill paused'
  } else if (server.read_only) {
    aboutState.textContent = tr('Только чтение')
    aboutState.className = 'status-pill paused'
  } else {
    aboutState.textContent = tr('Работает')
    aboutState.className = 'status-pill online'
  }

  const { origin, local, lan } = serverOrigin()
  $('address').textContent = server.lan_guest_players ? origin.replace(/^https:/, 'http:') : origin
  let guideText = tr('Укажите этот адрес в настройках TorrServer в PRISMA, Lampa, VoKino или другом совместимом приложении.')
  if (server.lan_guest_players) guideText += tr(' В домашней сети отключите авторизацию в плеере.')
  if (local && !lan && !(server.addresses || []).includes('0.0.0.0')) {
    guideText = server.embedded
      ? tr('Сервер доступен на этом устройстве. Для подключения телевизора проверьте доступ в домашней сети в приложении.')
      : tr('Доступ только с этого компьютера. Проверьте сеть и порт. Для запуска без рабочего стола добавьте --lan.')
  }
  if (server.gst) guideText += tr(' Доступен GStreamer.')
  else if (server.hls) guideText += tr(' Доступен HLS через FFmpeg.')
  $('guide').textContent = guideText

  const max = Math.max(1, (server.memory_mib || 256) * mib)
  $('about-cache-mode').textContent = server.use_disk ? tr('Временный файл на диске') : tr('Оперативная память (RAM)')
  $('about-cache-used').textContent = server.use_disk
    ? bytes(server.cache_bytes)
    : bytes(server.cache_bytes) + ' / ' + bytes(max)
  $('about-reserved').textContent = bytes(server.reserved_bytes || 0)
  $('about-readers-row').hidden = !server.max_readers
  $('about-readers').textContent = (server.active_readers || 0) + ' / ' + server.max_readers
  $('about-memory').hidden = !!server.use_disk
  $('about-memory').value = Math.min(100, (100 * (server.cache_bytes || 0)) / max)

  const activeCount = items.filter(isActive).length
  const totalSize = items.reduce((sum, item) => sum + (item.torrent_size || 0), 0)
  $('about-torrents').textContent = String(items.length)
  $('about-active').textContent = String(activeCount)
  $('about-size').textContent = bytes(totalSize)

  const caps = [
    [tr('Веб-плееры'), Boolean(server.web_players?.length || server.custom_web_player)],
    ['GStreamer', server.gst],
    ['FFmpeg HLS', server.hls && !server.gst],
    ['Torznab', server.torznab],
    ['RuTor', server.rutor],
    ['WebDAV', server.webdav],
    ['FUSE', server.fuse],
    ['Telegram', server.telegram],
    ['DLNA', server.dlna],
    ['Bonjour', server.bonjour],
    ['MSX', server.msx],
    ['HTTPS / TLS', server.ssl],
    [tr('Администратор'), server.admin],
    [tr('Автономный режим'), server.offline],
  ]
  const capsEl = $('about-caps')
  capsEl.replaceChildren()
  for (const [name, on] of caps) {
    capsEl.append(node('span', 'cap-chip' + (on ? ' on' : ''), name))
  }

  $('about-dav').hidden = !server.webdav
  $('about-dlna').hidden = !server.dlna
}

$('copy-address').onclick = action(() => copy($('address').textContent, tr('Адрес скопирован')))

/* Sidebar Server Actions: Drop Active, Power Toggle, Shutdown */

$('nav-drop-active').onclick = action(async () => {
  const activeCount = items.filter(isActive).length
  if (!activeCount) return message(tr('Нет активных торрентов'))
  const ok = await ask({
    heading: tr('Удалить активные торренты?'),
    body:
      tr('Остановить и выгрузить из кэша активные раздачи (') +
      activeCount +
      tr(')? Сохранённые торренты останутся в библиотеке, а временные будут удалены.'),
    okLabel: tr('Остановить активные'),
    danger: true,
  })
  if (!ok) return
  await request('/torrents', { action: 'drop_active' })
  setSidebarOpen(false)
  message(tr('Активные торренты остановлены'))
  await refresh()
})

async function togglePower() {
  if (!server || !server.admin || server.read_only) return
  const enabled = server.enabled !== false
  if (enabled) {
    const ok = await ask({
      heading: tr('Выключить сервер?'),
      body: tr('Все активные раздачи будут остановлены, а потоки для плееров приостановлены. Веб-панель останется доступной, чтобы включить сервер снова.'),
      okLabel: tr('Выключить сервер'),
      danger: true,
    })
    if (!ok) return
  }
  await request('/power', { enabled: !enabled })
  setSidebarOpen(false)
  message(enabled ? tr('Сервер выключен') : tr('Сервер включён'))
  await refresh()
}

$('nav-power').onclick = action(togglePower)
$('about-power').onclick = action(togglePower)
$('banner-enable').onclick = action(togglePower)
$('detail-enable').onclick = action(togglePower)

async function shutdownProcess() {
  if (!server || !server.admin || server.read_only) return
  const ok = await ask({
    heading: tr('Завершить процесс CrabServer?'),
    body: tr('Сервер полностью остановит работу и закроет веб-панель. Включить его снова можно будет только повторным запуском программы.'),
    okLabel: tr('Завершить процесс'),
    danger: true,
  })
  if (!ok) return
  clearTimeout(refreshTimer)
  await request('/shutdown', { confirm: true })
  setSidebarOpen(false)
  $('health').textContent = tr('Остановлен')
  $('health').className = 'status-pill offline'
  $('about-state').textContent = tr('Остановлен')
  $('about-state').className = 'status-pill offline'
  message(tr('Сервер завершает работу'))
}

$('nav-shutdown').onclick = action(shutdownProcess)
$('about-shutdown').onclick = action(shutdownProcess)

/* Polling & Navigation */

async function refresh() {
  const id = ++generation
  clearTimeout(refreshTimer)
  try {
    if (securityPanel.holdingSecret) return
    const [info, list] = await Promise.all([request('/version'), request('/torrents', { action: 'summary' })])
    if (id !== generation) return
    if (info.role === 'viewer') info.read_only = true
    server = info
    items = list
    loadedOnce = true
    updateTelemetry()
    serverUpdates.sync(info)

    if (!settings) {
      const openPanel = routeState.view === 'settings'
      const [values, extras] = await Promise.all([
        request('/settings', { action: 'get' }),
        openPanel ? fetchPreferences(info) : null,
      ])
      if (id !== generation) return
      settings = values
      configurePosterPickers()
      if (openPanel) showPreferences(extras)
    }

    if (routeState.view === 'settings' && info.admin) updateCatalogStatus()
    else if (routeState.view === 'library') drawLibrary()
    else if (routeState.view === 'search') drawSearchView()
    else if (routeState.view === 'detail') await drawDetail(routeState.hash, id)
  } catch (error) {
    if (id !== generation || securityPanel.holdingSecret) return
    if (serverUpdates.restarting()) return
    $('health').textContent = tr('Нет связи')
    $('health').className = 'status-pill offline'
    $('about-state').textContent = tr('Нет связи')
    $('about-state').className = 'status-pill offline'
    report(error)
  } finally {
    if (id === generation && !document.hidden) {
      const busy =
        (current && [1, 2, 3].includes(current.stat)) || items.some(item => item.stat === 1 || item.stat === 2)
      refreshTimer = setTimeout(refresh, busy ? 1200 : 3500)
    }
  }
}

function navigate() {
  closeActiveSelect(false)
  const next = parseRoute()
  if (next.view === 'settings' && routeState.view === 'settings' && settings) {
    selectSettingsTab(requestedTab())
    return
  }
  if (routeState.view === 'add' && next.view !== 'add') posterPickers.add?.reset()
  if (routeState.view === 'settings') {
    firewall.activate(false)
    securityPanel.activate(false)
  }
  routeState = next
  setSidebarOpen(false)
  stopPlayer()
  transferStats.reset()
  current = null
  clearNotice()
  closeEditForm()
  $('file-list').replaceChildren()
  $('quick-play').hidden = true
  $('find-file').value = ''
  $('name').textContent = ''
  $('state').textContent = tr('Загрузка…')
  $('file-count').textContent = ''
  maxFiles = 100

  if (routeState.view === 'library') {
    lastLibraryRoute = routeState.category ? 'cat/' + routeState.category : ''
  }
  if (routeState.view === 'add') {
    const preCat = lastLibraryRoute.startsWith('cat/') ? lastLibraryRoute.slice(4) : ''
    $('add-category').value = Object.hasOwn(categories, preCat) ? preCat : ''
  }
  if (routeState.view === 'settings') {
    $('view-settings').setAttribute('aria-busy', 'true')
    settings = null
  }

  $('view-library').hidden = routeState.view !== 'library'
  $('view-add').hidden = routeState.view !== 'add'
  $('view-search').hidden = routeState.view !== 'search'
  $('view-detail').hidden = routeState.view !== 'detail'
  $('view-settings').hidden = routeState.view !== 'settings'
  $('view-about').hidden = routeState.view !== 'about'

  updateActiveNav()
  updateTopbarTitle('')
  if (loadedOnce) {
    if (routeState.view === 'library') drawLibrary()
    else if (routeState.view === 'search') drawSearchView()
    else if (routeState.view === 'about') updateAbout()
    else if (routeState.view === 'add') updateAddAvailability()
  }
  if (routeState.view === 'add' && (!server || (!server.read_only && server.enabled !== false))) {
    $('add-link').focus()
  } else if (routeState.view === 'search' && server && (server.torznab || server.rutor)) {
    $('keyword').focus()
  }
  window.scrollTo(0, 0)
  refresh()
}

/* Keyboard Shortcuts */

document.addEventListener('keydown', event => {
  if (event.defaultPrevented || event.altKey || event.metaKey || event.ctrlKey) return
  if (event.key === 'Escape' && !document.fullscreenElement) {
    if ($('confirm-dialog').open) return
    if (closeActiveSelect(true)) return
    if ($('sidebar').classList.contains('open')) {
      setSidebarOpen(false)
      return
    }
    if (!$('player').hidden) {
      stopPlayer()
      return
    }
    if (!$('edit').hidden) {
      closeEditForm()
      return
    }
    if (routeState.view !== 'library') {
      location.hash = lastLibraryRoute ? '#' + lastLibraryRoute : '#/'
    }
  }
})

window.addEventListener('hashchange', () => confirmNavigation())
document.addEventListener('visibilitychange', () => {
  if (document.hidden) clearTimeout(refreshTimer)
  else refresh()
})

initCustomSelects()
window.addEventListener('DOMContentLoaded', navigate)
