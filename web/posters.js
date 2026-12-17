'use strict'

const posterPickers = {}

function posterTitle(raw) {
  const name = raw.trim().replace(/\.torrent$/i, '')
  if (/^(?:[a-z][a-z0-9+.-]*:\/|magnet:|[0-9a-f]{40,}|[a-z2-7]{32}$)/i.test(name)) return ''
  if (/[\\]|(?:^|[?&])(?:xt|tr|xs|as|dn)=|^\/|\S\/\S|:\/\//i.test(name)) return ''
  return name
    .replace(/[._]+/g, ' ')
    .replace(/\s+(?:\(?\b(?:19|20)\d{2}\b|[[(]|S\d{1,2}E?\d*|сезон\s*\d|(?:480|720|1080|2160)p|4K|Blu-?ray|WEB-?DL|BDRip|HEVC|x26[45]).*$/i, '')
    .split(/\s+\/\s+/)[0]
    .replace(/\s+/g, ' ')
    .trim()
    .slice(0, 120)
}

function posterPicker(prefix) {
  const root = $(prefix + '-posters')
  const title = $(prefix + '-title')
  const category = $(prefix + '-category')
  const poster = $(prefix + '-poster')
  const link = $(prefix + '-link')
  const setup = node('a', '', tr('Настроить поиск постеров в TMDB'))
  setup.href = '#settings/app'
  const open = node('button', 'btn ghost small-btn', tr('Найти постер в TMDB'))
  open.type = 'button'
  const controls = node('div', 'poster-query')
  const query = node('input')
  query.type = 'search'
  query.maxLength = 120
  query.placeholder = tr('Фильм или сериал')
  query.setAttribute('aria-label', tr('Название для поиска в TMDB'))
  const language = node('select')
  language.setAttribute('aria-label', tr('Язык постера'))
  language.add(new Option('Русский', 'ru'))
  language.add(new Option('English', 'en'))
  language.value = panelLanguage
  const search = node('button', 'btn', tr('Найти'))
  search.type = 'button'
  const note = node('p', 'poster-note')
  note.setAttribute('role', 'status')
  const results = node('div', 'poster-options')
  controls.append(query, language, search)
  root.replaceChildren(setup, open, controls, note, results)

  let enabled = false
  let automatic = false
  let timer
  let pending
  let controller
  let generated = ''
  let lastQuery = ''
  let userChoice = false

  function suggestion(filename = '') {
    let source = title.value.trim() || filename
    if (!source && link && /^magnet:\?/i.test(link.value.trim())) {
      source = new URLSearchParams(link.value.trim().slice(8)).get('dn')
    }
    return posterTitle(source || '')
  }

  function cancel() {
    clearTimeout(timer)
    controller?.abort()
    pending = null
    controller = null
    lastQuery = ''
    results.replaceChildren()
    note.textContent = ''
  }

  function reset() {
    cancel()
    userChoice = false
    generated = ''
    query.value = ''
    controls.hidden = true
    open.hidden = !enabled
  }

  function configure() {
    const config = settings?.TMDBSettings
    root.hidden = !server.admin || server.read_only
    enabled = !root.hidden && typeof config?.APIKey === 'string' && Boolean(config.APIKey.trim())
    automatic = enabled && config.AutoSearch === true && !server.offline
    setup.hidden = enabled
    reset()
  }

  function updateSelection() {
    for (const button of results.children) {
      button.setAttribute('aria-pressed', String(poster.value.trim() === button.dataset.url))
    }
  }

  function choose(button, auto) {
    userChoice = !auto
    poster.value = button.dataset.url
    generated = auto ? poster.value : ''
    updateSelection()
    note.textContent = auto ? tr('Постер подобран автоматически') : tr('Постер выбран')
  }

  function option(item) {
    const button = node('button', 'poster-option')
    button.type = 'button'
    button.dataset.url = item.url
    button.title = item.title
    const cover = node('img')
    cover.alt = ''
    cover.referrerPolicy = 'no-referrer'
    cover.onerror = () => {
      if (!button.isConnected) return
      const selected = poster.value === button.dataset.url
      if (item.fallback && button.dataset.url !== item.fallback) {
        button.dataset.url = item.fallback
        if (selected) choose(button, Boolean(generated))
        cover.src = item.fallback
      } else {
        if (selected && generated) poster.value = generated = ''
        button.remove()
        if (!results.childElementCount) note.textContent = tr('Не удалось загрузить изображения')
      }
    }
    cover.src = item.url
    const kind = item.kind === 'tv' ? tr('Сериал') : tr('Фильм')
    const detail = item.year ? kind + ' · ' + item.year : kind
    button.append(cover, node('span', '', item.title), node('small', '', detail))
    button.onclick = () => choose(button, false)
    return button
  }

  function lookup(name, auto) {
    cancel()
    open.hidden = true
    controls.hidden = false
    query.value = name
    if (!enabled || !name) {
      query.focus()
      return
    }

    controller = new AbortController()
    const signal = controller.signal
    lastQuery = name
    note.textContent = tr('Ищем постеры…')
    pending = request('/tmdb/posters', { title: name, language: language.value }, signal)
      .then(items => {
        if (signal.aborted) return
        note.textContent = items.length ? tr('Выберите постер') : tr('Нет постеров. Уточните название.')
        results.replaceChildren(...items.map(option))
        updateSelection()
        if (!auto || userChoice || poster.value) return
        const index = items.findIndex(item =>
          item.title.toLowerCase() === name.toLowerCase() && (!category.value || item.kind === category.value),
        )
        if (index >= 0) choose(results.children[index], true)
      })
      .catch(error => {
        if (signal.aborted) return
        note.textContent = error.message
        lastQuery = ''
      })
    return pending
  }

  function canSuggest() {
    return automatic && !userChoice && !poster.value && ['', 'movie', 'tv'].includes(category.value)
  }

  function schedule() {
    if (generated && generated === poster.value) poster.value = generated = ''
    cancel()
    if (!canSuggest()) return
    const name = suggestion()
    if (name.length >= 2) timer = setTimeout(() => lookup(name, true), 650)
  }

  async function forAddition(filename) {
    const name = suggestion(filename)
    if (canSuggest() && name.length >= 2) {
      const match = name === lastQuery ? pending : lookup(name, true)
      // A slow or unreachable metadata service must not hold up the torrent.
      await Promise.race([match, new Promise(resolve => setTimeout(resolve, 1200))])
    }
    return poster.value.trim()
  }

  const manual = () => lookup(query.value.trim(), false)
  open.onclick = () => lookup(suggestion(), false)
  search.onclick = manual
  query.oninput = cancel
  language.onchange = manual
  query.onkeydown = event => {
    if (event.key === 'Enter') {
      event.preventDefault()
      manual()
    }
  }
  title.addEventListener('input', schedule)
  link?.addEventListener('input', schedule)
  category.addEventListener('change', schedule)
  poster.addEventListener('input', () => {
    generated = ''
    userChoice = true
    clearTimeout(timer)
    updateSelection()
  })
  return { configure, reset, schedule, forAddition }
}

function configurePosterPickers() {
  for (const prefix of ['add', 'edit']) {
    posterPickers[prefix] ??= posterPicker(prefix)
    posterPickers[prefix].configure()
  }
}
