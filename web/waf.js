'use strict'

// The journal is independent of the settings draft. Poll only while an
// administrator is looking at the live page, and never move a row in use.
const firewall = (() => {
  const form = $('waf-settings')
  const views = Array.from(form.querySelectorAll('[data-waf-view]'))
  const filters = Array.from(form.querySelectorAll('[data-waf-kind]'))
  const groups = Array.from(form.querySelectorAll('[data-waf-group]'))
  const search = $('waf-query')
  const clock = new Intl.DateTimeFormat(panelLocale, {
    hour: '2-digit',
    minute: '2-digit',
    second: '2-digit',
    hourCycle: 'h23',
  })
  let section = 'journal'
  let kind = 'all'
  let group = 'clients'
  let exact = null
  let before = null
  let open = false
  let paused = false
  let liveTimer
  let pending
  let page
  let newest
  let exportParams
  let exporting = false
  let controlling = false

  const categories = {
    scanners: ['Сканеры', 'Nuclei, Nmap, Nikto, Censys'],
    search: ['Поисковые роботы', 'Googlebot, YandexBot, Bingbot'],
    ai: ['ИИ-краулеры', 'GPTBot, ClaudeBot, PerplexityBot'],
    seo: ['SEO-сервисы', 'AhrefsBot, SemrushBot, MJ12bot'],
    social: ['Соцсети и мессенджеры', 'TelegramBot, WhatsApp, Discordbot'],
    monitoring: ['Мониторинг', 'UptimeRobot, Pingdom, Prometheus'],
    other: ['Другие роботы', 'Bot, Crawler, Spider'],
    tools: ['HTTP-библиотеки и утилиты', 'OkHttp, curl, Wget, Python'],
    empty: ['Пустой User-Agent', 'Клиент не передал своё имя.'],
  }
  const reasons = {
    builtin_domain: 'Встроенный запрет',
    domain: 'Запрещённый домен',
    origin: 'Источник не разрешён',
    host: 'Недопустимый Host',
    network: 'Вне локальной сети',
    ip_blacklist: 'IP в списке запретов',
    ip_allowlist: 'IP вне списка разрешений',
    missing_ip: 'IP неизвестен',
    temporary_ban: 'Временная блокировка',
    manual: 'Заблокирован вручную',
    credentials: 'Ошибка входа',
    auth_required: 'Требуется вход',
    player_handoff: 'Просмотр через приложение',
    admin_required: 'Нужны права администратора',
    handler_denied: 'Отказ сервера',
    bot_category: 'Категория заблокирована',
    agent_rule: 'Запрет User-Agent',
    invalid_agent: 'Недопустимый User-Agent',
    trap: 'Ловушка',
    rate: 'Превышен лимит',
    busy: 'Сервер занят',
    cache_budget: 'Исчерпан общий лимит кэша в RAM',
    active_torrent_limit: 'Достигнут лимит активных раздач',
    metadata_budget: 'Исчерпан лимит памяти для метаданных раздач',
    reader_limit: 'Достигнут лимит одновременных чтений сервера',
    torrent_reader_limit: 'Достигнут лимит чтений этой раздачи',
    stream_limit: 'Достигнут лимит потоков учётной записи',
    https: 'Переход на HTTPS',
    unmatched: 'Неизвестный путь',
    error: 'Ошибка запроса',
    cancelled: 'Клиент прервал запрос',
    allowed: 'Разрешено',
  }

  function purpose(event) {
    const path = event.route
    if (event.reason === 'trap') return tr('Обращение к ловушке')
    if (event.method === 'OPTIONS') return tr('Проверка доступа')
    if (path === '/torrents') {
      const tasks = {
        list: 'Список раздач',
        summary: 'Сводка раздач',
        get: 'Состояние раздачи',
        set: 'Изменение раздачи',
        add: 'Добавление раздачи',
        playlink: 'Выдача ссылки для плеера',
        rem: 'Удаление раздачи',
        drop: 'Остановка раздачи',
        drop_active: 'Остановка активных раздач',
        wipe: 'Очистка библиотеки',
        magnet: 'Получение magnet-ссылки',
      }
      return tr(tasks[event.action] || 'Управление раздачами')
    }
    if (path === '/robots.txt') return tr('Правила индексации')
    if (path === '/echo' || path === '/version') return tr('Проверка сервера')
    if (path === '/settings' || path.endsWith('/settings')) {
      if (event.action === 'def') return tr('Сброс настроек')
      if (event.action === 'set') return tr('Изменение настроек')
      if (event.action === 'get' || event.action === 'defaults' || event.method === 'GET') {
        return tr('Чтение настроек')
      }
      return tr('Настройки')
    }
    if (path === '/updates') {
      if (event.action === 'check') return tr('Проверка обновлений')
      if (event.action === 'install') return tr('Установка обновления')
      if (event.action === 'cancel') return tr('Отмена обновления')
      return tr('Состояние обновления')
    }
    if (path === '/waf/control') {
      if (event.action === 'ban') return tr('Блокировка IP')
      if (event.action === 'unban') return tr('Снятие блокировки')
      return tr('Управление WAF')
    }
    if (path.startsWith('/waf')) return tr('Управление WAF')
    if (path === '/viewed') {
      if (event.action === 'set') return tr('Сохранение позиции')
      if (event.action === 'rem') return tr('Удаление из истории')
      return tr('История просмотра')
    }
    if (path === '/cache') return tr('Состояние кэша')
    if (path.startsWith('/gst/')) {
      if (path.includes('/seg/')) return tr('Сегмент HLS')
      if (path.includes('/subs/')) return tr('Субтитры')
      if (path.endsWith('.m3u8')) return tr('Плейлист HLS')
      return 'GStreamer'
    }
    if (path.startsWith('/playlist') || event.action === 'm3u') return tr('Плейлист M3U')
    if (path.startsWith('/play/') || path.startsWith('/stream')) {
      if (event.action === 'stat') return tr('Состояние раздачи')
      if (event.action === 'preload') return tr('Предзагрузка')
      if (event.action === 'save') return tr('Добавление раздачи')
      if (event.method === 'HEAD') return tr('Проверка файла')
      return event.range ? tr('Часть файла') : tr('Воспроизведение')
    }
    if (path.startsWith('/subs/')) return tr('Субтитры')
    if (path.startsWith('/torznab/') || path.startsWith('/search')) return tr('Поиск')
    if (path.startsWith('/tmdb/')) return 'TMDB'
    if (path.startsWith('/dav')) return 'WebDAV'
    if (path.startsWith('/dlna/')) return 'DLNA'
    if (path.startsWith('/msx/')) return 'MSX'
    if (path.startsWith('/ssl/')) return 'HTTPS'
    if (path === '/mcp') return 'MCP'
    if (path.startsWith('/shutdown')) return tr('Завершение работы')
    if (path.startsWith('/cast/')) return tr('Трансляция')
    if (path.startsWith('/files/')) return tr('Локальные файлы')
    if (path.startsWith('/ffp/')) return tr('Анализ файла')
    if (path.startsWith('/download/')) return tr('Проверка скорости')
    if (path === '/power') return tr('Управление сервером')
    if (path === '/torrent/upload') return tr('Загрузка .torrent')
    if (path === '/*') return tr('Неизвестный путь')
    if (path === '/' || /\.(css|js|html|png|ico|svg)$/.test(path)) return tr('Веб-панель')
    return 'API'
  }

  for (const [id, [title, example]] of Object.entries(categories)) {
    const item = node('label', 'pref-toggle')
    const label = node('span', '', tr(title))
    label.append(node('small', '', tr(example)))
    const toggle = node('input')
    toggle.type = 'checkbox'
    toggle.setAttribute('role', 'switch')
    toggle.dataset.bot = id
    item.append(label, toggle)
    $('waf-categories').append(item)
  }

  function paintList(id, items) {
    if (!items) return
    $(id).replaceChildren(...items.map(item => node('li', '', item)))
  }

  function fill(values) {
    if (values.builtin_domains) {
      $('waf-builtin-count').textContent = '· ' + values.builtin_domains.length
    }
    paintList('waf-builtin-list', values.builtin_domains)
    paintList('waf-trap-list', values.builtin_traps)
    if (values.startup_player_origins) {
      $('waf-startup-sites').hidden = !values.startup_player_origins.length
      paintList('waf-startup-list', values.startup_player_origins)
    }
    const policy = values.protection
    for (const field of form.querySelectorAll('[data-policy]')) {
      const value = policy[field.dataset.policy]
      if (field.type === 'checkbox') field.checked = value
      else field.value = value
    }
    for (const field of form.querySelectorAll('[data-bot]')) {
      field.checked = policy.bot_categories.includes(field.dataset.bot)
    }
    $('waf-block').hidden = server.read_only
    $('waf-clear').hidden = server.read_only
    if (open) refresh()
  }

  function read() {
    const policy = {}
    for (const field of form.querySelectorAll('[data-policy]')) {
      if (field.type === 'checkbox') policy[field.dataset.policy] = field.checked
      else if (field.type === 'number') policy[field.dataset.policy] = field.valueAsNumber
      else policy[field.dataset.policy] = field.value.trim()
    }
    policy.bot_categories = Array.from(form.querySelectorAll('[data-bot]:checked'), item => item.dataset.bot)
    return policy
  }

  function toggleDraft() {
    $('waf-player-sites').hidden = form.elements.allow_all_players.checked
    $('waf-player-warning').hidden = server.auth
    $('waf-strict-playback').hidden = !server.auth
    const fields = $('waf-trap-fields')
    fields.hidden = !form.querySelector('[data-policy="traps"]').checked
    const footer = form.querySelector('.settings-footer')
    if (footer) footer.hidden = watching() && !form.classList.contains('dirty')
  }

  function watching() {
    return section === 'journal' || section === 'clients'
  }

  function show(view) {
    section = view
    for (const item of views) {
      const selected = item.dataset.wafView === view
      item.setAttribute('aria-pressed', String(selected))
      $(item.getAttribute('aria-controls')).hidden = !selected
    }
    $('waf-live-controls').hidden = !watching()
    toggleDraft()
    refresh()
  }

  function activate(visible) {
    open = visible && Boolean(server?.admin)
    if (!open) {
      stop()
      return
    }
    show(section)
  }

  function pause(value) {
    paused = value
    const button = $('waf-pause')
    const label = value ? tr('Продолжить') : tr('Пауза')
    button.title = label
    button.querySelector('span').textContent = label
    button.querySelector('use').setAttribute('href', value ? '#ic-play' : '#ic-pause')
    $('waf-live-controls').classList.toggle('paused', value)
    if (value) stop()
    else {
      before = null
      refresh()
    }
  }

  function stop() {
    clearTimeout(liveTimer)
    pending?.abort()
    pending = null
  }

  function available() {
    return open && watching() && !document.hidden && !form.hidden && !form.closest('[hidden]')
  }

  async function refresh() {
    stop()
    if (!available()) return
    const operation = new AbortController()
    pending = operation
    const params = new URLSearchParams({ kind, limit: 40 })
    if (before) params.set('before', before)
    if (exact) params.set(exact.key, exact.value)
    else if (search.value.trim()) params.set('q', search.value.trim())
    const problem = $('waf-problem')
    try {
      const result = await request('/waf/activity?' + params, undefined, operation.signal)
      if (pending !== operation) return
      page = result
      if (!before) newest = result.events[0]?.id
      exportParams = params
      problem.hidden = true
      $('waf-timestamp').textContent = tr('Обновлено в ') + clock.format(new Date())
      if (section === 'journal') renderJournal()
      else renderClients()
    } catch (error) {
      if (pending !== operation) return
      problem.hidden = false
      problem.textContent = tr('Не удалось обновить журнал. ') + error.message
      $('waf-empty').hidden = true
    } finally {
      if (pending === operation) {
        pending = null
        if (!paused && available()) liveTimer = setTimeout(refresh, 4000)
      }
    }
  }

  function button(label, handler, variant = '') {
    const control = node('button', 'btn small-btn ' + variant, label)
    control.type = 'button'
    control.onclick = handler
    return control
  }

  function cell(title, subtitle, style = '') {
    const group = node('span', 'waf-value ' + style)
    group.append(node('span', '', title))
    if (subtitle) group.append(node('small', '', subtitle))
    return group
  }

  function reasonText(reason) {
    return tr(reasons[reason] || reason)
  }

  function clientName(client) {
    if (client.category === 'empty') return tr('Пустой User-Agent')
    if (client.name === '—') return tr('Клиент неизвестен')
    return client.name
  }

  function eventRow(event) {
    const entry = node('details', 'waf-entry')
    const summary = node('summary', 'waf-row')
    const domain = event.site.host
    const name = clientName(event.client)
    const result = event.denied ? 'denied' : event.status >= 400 ? 'failed' : 'allowed'
    const command = [event.action, event.range && 'Range'].filter(Boolean).join(' · ')
    const method = event.method + ' ' + (event.trap || event.route)
    const when = new Date(event.time)
    const status = cell(event.status, reasonText(event.reason), 'waf-result ' + result)
    summary.append(
      cell(clock.format(when), event.elapsed_ms + tr(' мс'), 'waf-time'),
      cell(event.ip || '—', domain && domain !== event.ip ? domain : name, 'waf-who'),
      cell(method, purpose(event), 'waf-what'),
      status,
      icon('chevron')
    )
    entry.append(summary)
    entry.ontoggle = () => {
      if (!entry.open) return
      pause(true)
      if (entry.children.length > 1) return
      const extra = node('div', 'waf-details')
      const facts = node('dl', 'waf-facts')
      function fact(key, value) {
        if (!value) return
        const pair = node('div')
        pair.append(node('dt', '', tr(key)), node('dd', '', value))
        facts.append(pair)
      }
      fact('Дата и время', when.toLocaleString(panelLocale))
      fact('Клиент по User-Agent', name)
      fact('Категория', event.client.category && tr(categories[event.client.category][0]))
      fact('Учётная запись', event.account)
      fact('Права администратора', event.admin ? tr('Да') : tr('Нет'))
      fact('Команда', command)
      fact('IP для блокировки', event.target_ip)
      if (event.minutes) fact('Срок', event.minutes + tr(' мин'))
      fact('Источник', domain && event.site.header + ' · ' + domain)
      fact('Правило', event.site.rule || event.trap)
      fact('Результат', event.status + ' · ' + reasonText(event.reason))
      if (event.auto_ban) fact('Действие', tr('IP временно заблокирован'))
      extra.append(facts)
      const actions = node('div', 'waf-tools')
      if (event.ip) {
        actions.append(button(tr('Все запросы IP'), () => filterClient('ip', event.ip)))
        if (canBlock(event.ip)) {
          actions.append(button(tr('Заблокировать IP'), () => prepareBan(event.ip)))
        }
      }
      if (domain && !event.site.rule && !server.read_only && !sameHost(domain)) {
        actions.append(button(tr('Запретить домен'), () => addDomain(domain)))
      }
      extra.append(actions)
      entry.append(extra)
    }
    return entry
  }

  function sameHost(host) {
    return host === location.hostname.replace(/^\[|\]$/g, '').replace(/\.$/, '')
  }

  function canBlock(ip) {
    return !server.read_only && ip !== page.current_ip && ip !== '::1'
      && !ip.startsWith('127.') && !page.bans.some(item => item.ip === ip)
  }

  function renderJournal() {
    for (const [key, count] of Object.entries(page.counts)) {
      const field = $('waf-count-' + key)
      if (field) field.textContent = count.toLocaleString(panelLocale)
    }
    const note = {
      off: tr('Журнал выключен. Для включения откройте «Защита».'),
      security: tr('Записываются запреты, боты и ошибки.'),
      all: tr('Запросы за сутки'),
    }
    const retention = tr(' · Лимит ') + page.capacity.toLocaleString(panelLocale) + tr(' записей')
    $('waf-policy-note').textContent = note[page.mode] + (page.mode === 'off' ? '' : retention)
    $('waf-events').replaceChildren(...page.events.map(eventRow))
    $('waf-empty').hidden = Boolean(page.events.length) || page.mode === 'off'
    $('waf-empty').textContent = page.counts.total
      ? tr('Нет совпадений. Измените фильтр или строку поиска.')
      : tr('Событий пока нет. Откройте плеер или обновите панель.')
    $('waf-newest').hidden = !before
    $('waf-older').hidden = !page.more
    $('waf-page').textContent = tr('На странице · ') + page.events.length
    $('waf-export').disabled = exporting || !page.events.length
    $('waf-clear').disabled = server.read_only || !page.counts.total
  }

  function metric(label, value, style = '') {
    const item = node('span', 'waf-metric ' + style)
    item.append(node('small', '', label), node('span', '', value.toLocaleString(panelLocale)))
    return item
  }

  function renderClients() {
    $('waf-your-ip').textContent = tr('Ваш IP · ') + page.current_ip
    $('waf-ban-count').textContent = page.bans.length
    $('waf-identity').textContent = { clients: 'IP', sites: tr('Сайт'), agents: tr('Бот') }[group]
    $('waf-client-feed').hidden = !page[group].length
    const bans = $('waf-bans')
    const visitors = $('waf-visitors')
    bans.replaceChildren()
    visitors.replaceChildren()
    if (!page.bans.length) {
      bans.append(node('p', 'hint', tr('Временных блокировок нет.')))
    }
    for (const ban of page.bans) {
      const row = node('div', 'waf-client')
      const until = clock.format(Date.now() + ban.remaining * 1000)
      row.append(cell(ban.ip, reasonText(ban.reason)), node('span', 'hint', tr('До ') + until))
      if (!server.read_only) {
        row.append(button(tr('Разблокировать'), action(async () => {
          await command({ action: 'unban', ip: ban.ip })
        })))
      }
      bans.append(row)
    }
    for (const tab of groups) {
      const key = tab.dataset.wafGroup
      tab.setAttribute('aria-pressed', String(key === group))
      $('waf-group-' + key).textContent = page.counts[key].toLocaleString(panelLocale)
    }
    const empty = {
      clients: 'Клиенты появятся после первых записей в журнале.',
      sites: 'В журнале нет запросов с указанным сайтом.',
      agents: 'В журнале пока нет распознанных ботов.',
    }
    const count = page.counts[group]
    const note = $('waf-client-note')
    note.hidden = count === 1
    if (!count) {
      note.textContent = tr(empty[group])
    } else if (count > page[group].length) {
      const shown = page[group].length + tr(' из ') + count.toLocaleString(panelLocale)
      note.textContent = tr('Сначала самые активные. Показано ') + shown
    } else {
      note.textContent = tr('Сначала самые активные')
    }

    for (const visitor of page[group]) {
      const row = node('div', 'waf-client')
      const actions = node('div', 'waf-tools')
      const key = { clients: 'ip', sites: 'site', agents: 'bot' }[group]
      const value = visitor.ip || visitor.name
      actions.append(button(tr('Запросы'), () => filterClient(key, value)))
      const identity = visitorIdentity(visitor, actions)
      const last = clock.format(visitor.latest)
      const alerts = []
      if (visitor.traps) alerts.push(tr('Ловушки') + ' · ' + visitor.traps.toLocaleString(panelLocale))
      if (visitor.bots) alerts.push(tr('Боты') + ' · ' + visitor.bots.toLocaleString(panelLocale))
      if (alerts.length) identity.append(node('small', '', alerts.join('  /  ')))
      row.append(
        identity,
        metric(tr('Запросы'), visitor.requests),
        metric(tr('Отказы'), visitor.denied, visitor.denied ? 'denied' : ''),
        metric(tr('Последний запрос'), last, 'waf-latest'),
        actions
      )
      visitors.append(row)
    }
  }

  function visitorIdentity(visitor, actions) {
    if (group === 'agents') {
      const category = visitor.category
      actions.append(button(tr('Настроить категорию'), () => {
        show('protection')
        const input = form.querySelector('[data-bot="' + category + '"]')
        input.closest('label').scrollIntoView({ block: 'center' })
        input.focus({ preventScroll: true })
      }, 'ghost'))
      return cell(visitor.name, tr(categories[category][0]))
    }
    if (group === 'sites') {
      if (!server.read_only && !visitor.rule && !sameHost(visitor.name)) {
        actions.append(button(tr('Запретить домен'), () => addDomain(visitor.name), 'ghost'))
      }
      return cell(visitor.name, visitor.rule && tr('Правило') + ' · ' + visitor.rule)
    }
    if (visitor.can_ban && !server.read_only) {
      actions.append(button(tr('Блокировать'), () => prepareBan(visitor.ip), 'ghost'))
    }
    const who = visitor.ip + (visitor.ip === page.current_ip ? tr(' · Вы') : '')
    const site = visitor.host === visitor.ip ? null : visitor.host
    const device = [visitor.account, clientName(visitor.client), site].filter(Boolean).join(' · ')
    return cell(who, device)
  }

  async function command(data) {
    if (server.read_only || controlling) return
    controlling = true
    try {
      await request('/waf/control', data)
      if (data.action === 'ban') $('waf-ban-ip').value = ''
      if (data.action === 'clear') before = null
      await refresh()
      const done = {
        ban: 'IP временно заблокирован',
        unban: 'Блокировка снята',
        clear: 'Журнал очищен',
      }
      message(tr(done[data.action]))
    } finally {
      controlling = false
    }
  }

  function addDomain(host) {
    show('access')
    const field = form.elements.referers
    const items = field.value.trim().split('\n').filter(Boolean)
    if (!items.includes(host)) items.push(host)
    field.value = items.join('\n')
    field.dispatchEvent(new Event('input', { bubbles: true }))
    field.focus()
    field.setSelectionRange(field.value.length, field.value.length)
    field.scrollTop = field.scrollHeight
    message(tr('Домен добавлен в черновик. Для применения нажмите «Сохранить».'))
  }

  function prepareBan(ip) {
    show('clients')
    const field = $('waf-ban-ip')
    field.value = ip
    field.scrollIntoView({ block: 'center' })
    field.focus({ preventScroll: true })
  }

  $('waf-show-bans').onclick = () => {
    const title = $('waf-ban-title')
    title.scrollIntoView({ block: 'start' })
    title.focus({ preventScroll: true })
  }
  $('waf-back-clients').onclick = () => {
    window.scrollTo(0, 0)
    $('waf-show-bans').focus({ preventScroll: true })
  }

  function setKind(key) {
    kind = key
    before = null
    for (const filter of filters) {
      filter.setAttribute('aria-pressed', String(filter.dataset.wafKind === key))
    }
  }

  function filterClient(key, value) {
    setKind('all')
    exact = { key, value }
    search.value = value
    show('journal')
    search.focus()
  }

  for (const view of views) {
    view.onclick = () => {
      show(view.dataset.wafView)
      window.scrollTo(0, 0)
    }
  }
  for (const tab of groups) {
    tab.onclick = () => {
      group = tab.dataset.wafGroup
      if (page) renderClients()
      else refresh()
    }
  }
  for (const filter of filters) {
    filter.onclick = () => {
      setKind(filter.dataset.wafKind)
      refresh()
    }
  }

  search.oninput = () => {
    before = null
    exact = null
    stop()
    liveTimer = setTimeout(refresh, 200)
  }
  search.onkeydown = event => {
    if (event.key === 'Enter') {
      event.preventDefault()
      refresh()
    }
  }
  $('waf-ban-ip').onkeydown = event => {
    if (event.key === 'Enter') {
      event.preventDefault()
      $('waf-ban').click()
    }
  }
  $('waf-ban').onclick = action(async () => {
    const ip = $('waf-ban-ip').value.trim()
    const minutes = Number($('waf-ban-duration').value)
    if (!ip || !page || !canBlock(ip)) {
      $('waf-ban-ip').focus()
      message(tr('Укажите другой удалённый IP.'))
      return
    }
    const ok = await ask({
      heading: tr('Заблокировать IP?'),
      body: ip + ' · ' + minutes + tr(' мин. Все новые запросы с этого адреса будут отклонены.'),
      okLabel: tr('Заблокировать'),
      danger: true,
    })
    if (ok) await command({ action: 'ban', ip, minutes })
  })
  $('waf-clear').onclick = action(async () => {
    const ok = await ask({
      heading: tr('Очистить журнал?'),
      body: tr('Все записи и статистика клиентов будут удалены. Правила и блокировки сохранятся.'),
      okLabel: tr('Очистить'),
      danger: true,
    })
    if (ok) await command({ action: 'clear' })
  })
  $('waf-export').onclick = action(async () => {
    if (exporting || !page?.events.length) return
    exporting = true
    $('waf-export').disabled = true
    try {
      // Keep the filters and upper bound of the displayed snapshot even
      // if live updates arrive while we read subsequent pages.
      const params = new URLSearchParams(exportParams)
      const capacity = page.capacity
      let events = page.events
      if (page.more || params.has('before')) {
        params.set('limit', 200)
        params.set('before', newest + 1)
        events = []
        while (events.length < capacity) {
          const result = await request('/waf/activity?' + params)
          events.push(...result.events)
          if (!result.more || !result.events.length) break
          params.set('before', result.events[result.events.length - 1].id)
        }
      }
      const download = node('a')
      const data = new Blob([JSON.stringify(events, null, 2)], { type: 'application/json' })
      download.href = URL.createObjectURL(data)
      download.download = 'CrabServer-WAF-' + Date.now() + '.json'
      download.click()
      setTimeout(() => URL.revokeObjectURL(download.href), 2000)
    } finally {
      exporting = false
      $('waf-export').disabled = !page?.events.length
    }
  })
  $('waf-older').onclick = () => {
    if (!page?.more) return
    before = page.events[page.events.length - 1].id
    pause(true)
    refresh()
    search.scrollIntoView({ block: 'center' })
  }
  $('waf-newest').onclick = () => {
    pause(false)
    search.scrollIntoView({ block: 'center' })
  }
  $('waf-refresh').onclick = refresh
  $('waf-pause').onclick = () => pause(!paused)
  form.addEventListener('focusin', event => {
    if (event.target.closest('#waf-events, #waf-visitors, #waf-bans')) pause(true)
  })
  form.addEventListener('invalid', event => {
    const pane = event.target.closest('.waf-pane')
    if (pane?.hidden) show(pane.id.slice(4))
    if (event.target.closest('#waf-trap-fields')) $('waf-trap-fields').hidden = false
  }, true)
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) stop()
    else if (!paused && available()) refresh()
  })

  return { activate, fill, read, toggleDraft }
})()
