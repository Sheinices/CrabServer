'use strict'

/* Each tab owns its draft. Only send fields that differ from its last save. */

const preferences = $('view-settings')
const settingsTabs = Array.from(preferences.querySelectorAll('[role=tab]'))
const gstForm = $('gst-settings')
const storageForm = $('storage-settings')
const tlsForm = $('tls-settings')
const serverForms = [$('config'), $('network-settings'), $('catalogs'), $('app-settings')]
const tabForms = [...serverForms, $('waf-settings'), gstForm]
const actionBars = new Map()
const saved = new Map()
const playerNames = new Map(Array.from($('external-player').options, option => [option.value, option.textContent]))
let gstSettings
let defaultSettings
let currentTab
let playerChoice = readLocal('player', '')
let leaving = false

function readLocal(key, fallback) {
  try {
    return localStorage.getItem('crabserver-' + key) ?? fallback
  } catch {
    return fallback
  }
}

const languageChoice = $('panel-language')
languageChoice.value = panelLanguage
languageChoice.onchange = () => {
  const next = languageChoice.value
  if (next === panelLanguage) return
  if (hasPendingSettings() || preferences.querySelector('[aria-busy="true"]')) {
    languageChoice.value = panelLanguage
    message(tr('Сохраните или отмените изменения перед сменой языка.'))
    return
  }
  try {
    localStorage.setItem('crabserver-language', next)
    location.reload()
  } catch {
    languageChoice.value = panelLanguage
    message(tr('Браузер не разрешил сохранить язык панели.'))
  }
}

function externalPlayerLink(path) {
  const name = playerNames.get(playerChoice)
  if (!playerChoice || !name) return null
  const link = node('a', 'btn small-btn', name)
  const url = location.origin + path
  if (playerChoice === 'vlc') link.href = 'vlc://' + url
  else if (playerChoice === 'iina') link.href = 'iina://weblink?url=' + encodeURIComponent(url)
  else link.href = playerChoice + '://x-callback-url/play?url=' + encodeURIComponent(url)
  link.title = tr('Открыть в ') + name
  return link
}

function requestedTab() {
  return location.hash.split('/').pop()
}

function selectedPanel(tab) {
  return $(tab.getAttribute('aria-controls'))
}

async function selectSettingsTab(key, changeHash = false) {
  const requested = settingsTabs.find(tab => !tab.hidden && tab.dataset.tab === key)
  const active = requested && !requested.disabled ? requested : $('tab-general')
  if (active !== currentTab && securityPanel.pending && !await securityPanel.canLeave()) {
    history.replaceState(null, '', '#settings/security')
    return
  }
  for (const tab of settingsTabs) {
    const selected = tab === active
    tab.setAttribute('aria-selected', String(selected))
    tab.tabIndex = selected ? 0 : -1
    selectedPanel(tab).hidden = !selected
  }
  currentTab = active
  if (active !== $('tab-general')) lastProTab = null
  firewall.activate(active === $('tab-waf'))
  securityPanel.activate(active === $('tab-security'))
  const name = active.dataset.tab
  if (changeHash || requested?.disabled) {
    history.replaceState(null, '', name === 'general' ? '#settings' : '#settings/' + name)
  }
  window.scrollTo(0, 0)
  const list = active.parentElement
  const left = active.offsetLeft - (list.clientWidth - active.offsetWidth) / 2
  list.scrollLeft = Math.max(0, left)
}

for (const tab of settingsTabs) {
  tab.onclick = () => selectSettingsTab(tab.dataset.tab, true)
  tab.onkeydown = async event => {
    const visible = settingsTabs.filter(button => !button.hidden && !button.disabled)
    const index = visible.indexOf(tab)
    const n = visible.length
    let next
    if (event.key === 'ArrowLeft') next = (index - 1 + n) % n
    else if (event.key === 'ArrowRight') next = (index + 1) % n
    else if (event.key === 'Home') next = 0
    else if (event.key === 'End') next = n - 1
    else return
    event.preventDefault()
    await selectSettingsTab(visible[next].dataset.tab, true)
    currentTab.focus({ preventScroll: true })
  }
}

function hasPendingSettings() {
  return routeState.view === 'settings' && settingsTabs.some(tab => tab.classList.contains('changed'))
}

async function confirmNavigation() {
  if (leaving) return
  if (hasPendingSettings() && parseRoute().view !== 'settings') {
    const name = currentTab.dataset.tab
    const target = location.hash
    history.replaceState(null, '', name === 'general' ? '#settings' : '#settings/' + name)
    leaving = true
    const discard = securityPanel.holdingSecret ? await securityPanel.canLeave() : await ask({
      heading: tr('Выйти без сохранения?'),
      body: tr('В настройках остались изменения. При выходе они будут потеряны.'),
      okLabel: tr('Выйти'),
      danger: true,
    })
    leaving = false
    if (!discard) return
    history.replaceState(null, '', target || '#/')
  }
  navigate()
}

window.addEventListener('beforeunload', event => {
  if (hasPendingSettings()) {
    event.preventDefault()
    event.returnValue = ''
  }
})

const proTabs = [$('tab-advanced'), $('tab-gst')]
let lastProTab

function updateProMode() {
  const simple = !$('pro-mode').checked
  preferences.classList.toggle('simple', simple)
  for (const tab of proTabs) {
    tab.disabled = simple
    if (simple) tab.title = tr('Включите ПРО-режим, чтобы открыть вкладку')
    else tab.removeAttribute('title')
  }
  const hint = $('pro-hint')
  hint.hidden = !simple
  hint.textContent = !simple ? '' : $('tab-gst').hidden
    ? tr('ПРО-режим открывает расширенные настройки и точный ввод значений кэша.')
    : tr('ПРО-режим открывает расширенные настройки, GStreamer и точный ввод значений кэша.')
  for (const slider of $('config').querySelectorAll('[data-for]')) {
    slider.id = 'range-' + slider.dataset.for
    slider.previousElementSibling.htmlFor = simple ? slider.id : 'num-' + slider.dataset.for
  }
}

function changeProMode() {
  closeActiveSelect(false)
  updateProMode()
  if (currentTab?.disabled) {
    lastProTab = currentTab
    selectSettingsTab('general', true)
  } else if ($('pro-mode').checked && currentTab === $('tab-general') && lastProTab) {
    selectSettingsTab(lastProTab.dataset.tab, true)
    lastProTab = null
  }
  try {
    localStorage.setItem('crabserver-pro', String($('pro-mode').checked))
  } catch {
    message(tr('Режим изменён до закрытия страницы'))
  }
}

// On phones the title bar has room for the switch, leaving two full
// rows for the settings tabs without a horizontal scroll gesture.
const phoneSettings = matchMedia('(max-width: 680px)')
const proSwitch = preferences.querySelector('.pro-switch')
function placeProSwitch() {
  if (phoneSettings.matches) $('theme-toggle').before(proSwitch)
  else $('settings-switcher').append(proSwitch)
}

phoneSettings.addEventListener('change', placeProSwitch)
placeProSwitch()
$('pro-mode').checked = readLocal('pro', 'true') === 'true'
$('pro-mode').onchange = changeProMode
updateProMode()

async function fetchPreferences(info) {
  const native = info.gst && (info.admin || info.web_players?.length || info.custom_web_player)
  const [defaults, gst, echo, storage, waf, tls, discovery] = await Promise.all([
    request('/settings', { action: 'defaults' }),
    native ? request('/gst/settings') : null,
    native ? request('/gst/echo') : null,
    info.admin ? request('/storage/settings') : null,
    info.admin ? request('/waf') : null,
    info.admin ? request('/ssl/status') : null,
    info.admin && !info.embedded ? request('/settings', { action: 'discovery' }) : null,
  ])
  return { defaults, gst, echo, storage, waf, tls, discovery }
}

function showPreferences({ defaults, gst, echo, storage, waf, tls, discovery }) {
  saved.clear()
  defaultSettings = defaults
  gstSettings = gst && echo?.capabilities ? {
    ...echo.capabilities,
    config: gst.config,
    defaults: gst.defaults,
    runtime: gst.runtime,
    discoverer: echo.gst_discoverer?.works,
  } : null
  for (const item of preferences.querySelectorAll('[data-admin]')) item.hidden = !server.admin
  for (const tab of settingsTabs) tab.classList.remove('changed')
  $('tab-gst').hidden = !gstSettings
  lastProTab = null
  updateProMode()
  $('settings-access').hidden = server.admin && !server.read_only
  $('settings-access').textContent = server.role && !server.admin
    ? tr('Изменять настройки сервера может администратор.')
    : server.read_only
    ? tr('Сервер запущен в режиме чтения. Сохранение отключено.')
    : tr('Для управления трекерами, поиском и WAF откройте панель на самом сервере.')
  $('discovery-note').textContent = server.embedded
    ? tr('Во встроенном сервере DLNA отключён. Если приложение поддерживает Bonjour, включите его в настройках приложения.')
    : server.offline
    ? tr('В автономном режиме сервер не отправляет сетевые объявления.')
    : tr('Для подключения плеера по адресу эти параметры можно оставить выключенными.')
  $('dav-note').textContent = server.webdav
    ? tr('Файлы доступны в /dav/.')
    : tr('Для доступа к файлам запустите сервер с параметром --webdav.')
  if (tls) {
    showCertificate(tls)
  }
  if (discovery) configureBonjour(discovery)
  for (const form of serverForms) {
    if (!form.hasAttribute('data-admin') || server.admin) fillForm(form, settings)
  }
  if (storage) fillForm(storageForm, storage)
  if (waf) fillForm($('waf-settings'), waf)
  if (gstSettings) fillForm(gstForm, gstSettings.config)
  preferences.removeAttribute('aria-busy')
  selectSettingsTab(requestedTab())
}

/* Numeric controls accept precise values outside the slider's quick range. */

for (const box of preferences.querySelectorAll('.stepper')) {
  const field = box.querySelector('input')
  const title = field.labels[0].textContent
  for (const direction of [-1, 1]) {
    const decrease = direction < 0
    const button = node('button', 'step-button', decrease ? '−' : '+')
    button.type = 'button'
    button.setAttribute('aria-label', (decrease ? tr('Уменьшить ') : tr('Увеличить ')) + '«' + title + '»')
    button.setAttribute('aria-controls', field.id)
    button.onclick = () => {
      if (decrease) field.stepDown()
      else field.stepUp()
      field.dispatchEvent(new Event('input', { bubbles: true }))
    }
    if (decrease) box.prepend(button)
    else box.append(button)
  }
}

function syncRanges(form) {
  for (const box of form.querySelectorAll('.stepper')) {
    const field = box.querySelector('input')
    box.firstElementChild.disabled = field.disabled || field.valueAsNumber <= Number(field.min)
    box.lastElementChild.disabled = field.disabled || field.valueAsNumber >= Number(field.max)
  }
  for (const slider of form.querySelectorAll('[data-for]')) {
    const number = form.elements[slider.dataset.for]
    if (number.value === '') continue
    const value = Number(number.value)
    if (number.name === 'CacheSize') {
      const disk = form.elements.UseDisk.value === 'true'
      const maximum = Math.max(1024, Math.ceil(value / 4) * 4)
      const limit = disk ? maximum : Math.min(maximum, server.memory_mib)
      const step = limit < 4 ? 1 / 64 : limit < 32 ? 1 : 4
      slider.min = slider.step = step
      slider.max = limit
    }
    slider.value = value
    const portion = (Number(slider.value) - Number(slider.min)) / (slider.max - slider.min)
    slider.style.setProperty('--fill', portion * 100 + '%')
    const unit = number.nextElementSibling.textContent
    slider.setAttribute('aria-valuetext', slider.value + ' ' + unit)
    const output = slider.parentElement.querySelector('.range-value')
    if (output) output.value = number.value + ' ' + unit
  }
}

function updateCache() {
  const form = $('config')
  const fields = form.elements
  const disk = fields.UseDisk.value === 'true'
  const requested = Math.max(0, Number(fields.CacheSize.value))
  const size = disk ? requested : Math.min(requested, server.memory_mib)
  const ahead = Math.min(100, Math.max(5, Number(fields.ReaderReadAHead.value)))
  const preload = Math.min(100, Math.max(0, Number(fields.PreloadCache.value)))
  const part = percent => bytes(size * mib * percent / 100)
  $('cache-total').textContent = bytes(size * mib)
  $('cache-behind-bar').style.width = 100 - ahead + '%'
  $('cache-behind-bar').hidden = ahead === 100
  $('cache-behind').textContent = (100 - ahead) + '% · ' + part(100 - ahead)
  $('cache-ahead').textContent = ahead + '% · ' + part(ahead)
  $('preload-size').textContent = '· ' + part(preload)
  $('disk-options').hidden = !disk || !server.admin
  const limit = $('limit')
  const limited = !disk && requested > size
  limit.classList.toggle('limit-warning', limited)
  if (disk) {
    if (!server.admin) {
      limit.textContent = tr('Каталог и срок хранения задаются на сервере.')
    } else if (fields.RemoveCacheOnDrop.checked) {
      limit.textContent = tr('Сохранённые файлы займут до ') + bytes(size * mib) + tr(' на каждую раздачу.')
    } else {
      limit.textContent = tr('Временный файл удаляется при закрытии раздачи.')
    }
  } else if (limited) {
    limit.textContent = tr('Доступно только ') + bytes(size * mib) + tr('. Для большего кэша выберите накопитель.')
  } else {
    limit.textContent = tr('Общий лимит оперативной памяти для кэша — ') + bytes(server.memory_mib * mib) + '.'
  }
  if (!disk && server.admin && !server.embedded && (limited || server.memory_mib < 256)) {
    limit.textContent += tr(' Лимит задаётся при запуске через --memory-mib или CRAB_MEMORY_MIB.')
  }
  $('read-window').textContent =
    tr('Для чтения вперёд доступно до ') + part(ahead) + tr(' на поток. Предел — 1024 части раздачи.')
}

function configureBonjour(discovery) {
  const host = $('network-settings').elements.MDNSHostname
  const fixed = tr('Задано при запуске сервера.')
  host.placeholder = discovery.default_hostname + '.local'
  host.toggleAttribute('data-fixed', Boolean(discovery.fixed_hostname))
  if (discovery.fixed_hostname) host.value = discovery.fixed_hostname
  $('mdns-host-hint').textContent = discovery.fixed_hostname
    ? fixed
    : tr('Например, для адреса cinema.local введите cinema. Оставьте поле пустым для автоматического имени.')

  const list = $('mdns-interfaces')
  list.replaceChildren()
  const locked = discovery.fixed_interfaces.length > 0
  const selected = locked ? discovery.fixed_interfaces : settings.MDNSInterfaces
  const available = new Map(Object.entries(discovery.interfaces))
  const names = new Set([...available.keys(), ...selected])
  for (const name of names) {
    const addresses = available.get(name)
    const label = node('label', 'pref-toggle')
    const caption = node('span', '', name)
    caption.append(node('small', '', addresses ? addresses.join(', ') : tr('Сейчас недоступен')))
    const field = node('input')
    field.type = 'checkbox'
    field.name = 'MDNSInterfaces'
    field.value = name
    field.setAttribute('role', 'switch')
    field.toggleAttribute('data-fixed', locked)
    field.checked = selected.includes(name)
    label.append(caption, field)
    list.append(label)
  }
  const hint = $('mdns-interface-hint')
  if (locked) hint.textContent = fixed
  else if (!names.size) hint.textContent = tr('Нет доступных интерфейсов. Проверьте адреса запуска сервера.')
  else hint.textContent = tr('Без выбора сервер определит сеть автоматически. Выбранные интерфейсы ограничат объявления Bonjour.')
}

function updateBonjour(fields) {
  const host = fields.MDNSHostname
  fields.EnableDLNA.disabled = fields.EnableBonjour.disabled = server.read_only || server.embedded
  $('mdns-options').hidden = server.embedded || !fields.EnableBonjour.checked
  // A hidden invalid input would block saving the switch back to off.
  if (!fields.EnableBonjour.checked && host.validity.customError) {
    host.value = saved.get($('network-settings')).MDNSHostname
  }
  const hostname = host.value.trim()
  const label = hostname.replace(/\.local\.?$/i, '')
  host.setCustomValidity(hostname && !/^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i.test(label)
    ? tr('Введите от 1 до 63 латинских букв, цифр или дефисов. Дефис допускается только внутри имени.')
    : '')
}

function updateNetwork() {
  const fields = $('network-settings').elements
  const tcp = fields.DisableTCP
  const utp = fields.DisableUTP
  fields.LPDIPv6.disabled = server.read_only || !fields.EnableIPv6.checked || !fields.EnableLPD.checked
  tcp.setCustomValidity(!tcp.checked && (!utp.checked || server.tcp_only)
    ? tr('Для подключения нужен хотя бы один доступный протокол.')
    : '')
  $('protocol-note').textContent = server.tcp_only
    ? tr('При текущем запуске доступен только TCP. Остальные параметры сохранятся для работы без ограничений.')
    : tr('Оставьте включённым хотя бы один протокол, TCP или µTP.')
  if (!server.admin) return
  updateBonjour(fields)
  fields.UploadRateLimit.disabled = server.read_only || !fields.DisableUpload.checked
  const port = fields.PeersListenPort
  const value = Number(port.value)
  port.setCustomValidity(value > 0 && value < 1024 ? tr('Введите 0 или порт от 1024 до 65535.') : '')
  port.disabled = server.read_only || server.fixed_peer_port != null
  if (server.fixed_peer_port != null) {
    port.closest('label').querySelector('small').textContent = tr('При запуске задан порт ') + server.fixed_peer_port + '.'
  }
  const external = [1, 3].includes(Number(fields.RetrackersMode.value))
  fields.UseTrackerMirrors.disabled = server.read_only || !external
  fields.TrackersListURL.disabled = server.read_only || !external
  fields.DefaultTrackers.disabled = server.read_only || !external
  $('stun-address').hidden = !fields.EnableWebTorrent.checked
  const webNote = $('webtorrent-note')
  if (server.tcp_only || fields.ForceEncrypt.checked) {
    webNote.textContent = tr('Для WebTorrent требуется запуск в сети без SOCKS и обязательного MSE/PE.')
  } else {
    webNote.textContent = tr('Поиск браузерных пиров через WSS и обмен данными по WebRTC.')
  }
  const note = $('trackers-note')
  if (server.offline) {
    note.textContent = tr('Сервер запущен с --offline. Трекеры заработают после запуска в сети.')
  } else if (!external) {
    note.textContent = tr('Список сохранится для режимов добавления и замены трекеров.')
  } else if (fields.UseTrackerMirrors.checked || fields.TrackersListURL.value.trim()) {
    note.textContent = tr('Поиск пиров начинается сразу. Сервер добавит новые трекеры, пока ждёт список файлов.')
  } else {
    note.textContent = tr('Сервер использует локальный список и файл trackers.txt.')
  }
}

function updateCatalogStatus() {
  const form = $('catalogs')
  const fields = form.elements
  const enabled = fields.EnableRutorSearch.checked
  $('rutor-options').hidden = !enabled
  if (!enabled || !server?.admin || !settings) return

  const index = server.rutor_index || {}
  const button = $('rutor-update')
  const changed = !settings.EnableRutorSearch || fields.RutorURL.value.trim() !== settings.RutorURL
  button.disabled = server.read_only || server.offline || index.busy || changed
  button.textContent = index.busy ? tr('Обновляем…') : tr('Обновить сейчас')
  const details = []
  if (index.bytes) {
    details.push(bytes(index.bytes))
    if (index.records) details.push(index.records.toLocaleString(panelLocale) + tr(' записей'))
    if (index.updated) details.push(new Date(index.updated * 1000).toLocaleString(panelLocale))
  } else {
    details.push(tr('Каталог ещё не загружен'))
  }
  if (server.read_only) details.push(tr('Только чтение'))
  else if (server.offline) details.push(tr('Обновление отключено флагом --offline'))
  else if (changed) details.push(tr('Сохраните настройки перед загрузкой'))
  else if (index.busy) details.push(tr('Загрузка и проверка'))
  else if (index.failed) details.push(tr('Не удалось обновить каталог. Проверьте адрес и подключение'))
  $('rutor-status').textContent = details.join(' · ')
}

$('rutor-update').onclick = async () => {
  $('rutor-update').disabled = true
  try {
    server.rutor_index = await request('/rutor/update', {})
  } catch (error) {
    message(error.message)
  } finally {
    updateCatalogStatus()
  }
}

/* HTTPS changes have an independent confirmation and never submit WAF or peer settings. */

function showCertificate(status) {
  $('ssl-info').textContent = status.enabled
    ? tr('HTTPS работает на порту ') + status.port + tr('. Управление сертификатом доступно в расширенных настройках.')
    : tr('HTTPS выключен. Для включения запустите сервер с параметром --ssl.')
  $('ssl-download').hidden = !status.enabled
  tlsForm.hidden = !status.enabled
  if (!status.enabled) return

  const cert = status.cert
  const source = {
    'self-signed': tr('Самоподписанный сертификат'),
    uploaded: tr('Загруженный сертификат'),
    user: tr('Сертификат из файлов на сервере'),
  }[cert.source]
  const update = {
    renew: tr('Перевыпуск за 30 дней до окончания срока'),
    reload: tr('Проверка внешних файлов раз в минуту'),
    manual: tr('Вручную'),
  }[status.cert_update]
  let mode = tr('HTTP на порту ') + status.http_port + tr(' и HTTPS на порту ') + status.port
  if (!status.http_enabled) mode = tr('Только HTTPS на порту ') + status.port
  else if (status.http_players) mode = tr('Панель по HTTPS, плееры по HTTP и HTTPS на порту ') + status.port
  else if (status.http_media) mode = tr('Панель по HTTPS, медиапотоки доступны по HTTP')
  else if (status.force_https) mode = tr('Перенаправление на HTTPS, порт ') + status.port
  $('tls-mode').textContent = mode
  $('tls-certificate').textContent =
    source + tr(' · до ') + new Date(cert.not_after).toLocaleDateString(panelLocale)
  const details = $('tls-details')
  details.replaceChildren()
  for (const [label, value] of [
    [tr('Владелец'), cert.subject],
    [tr('Кем выдан'), cert.issuer],
    [tr('Имена и адреса'), [...cert.dns_names, ...cert.ips].join(', ')],
    [tr('Обновление сертификата'), update],
    [tr('Доверие на сервере'), cert.trusted ? tr('Да') : tr('Нет')],
    ['SHA-256', cert.sha256],
  ]) {
    if (value) details.append(node('dt', '', label), node('dd', '', value))
  }
  const locked = status.read_only || status.cert_from_flags
  $('tls-controls').hidden = locked
  $('tls-lock').hidden = !locked
  $('tls-lock').textContent = status.cert_from_flags
    ? tr('Сертификат задан параметрами запуска сервера.')
    : tr('Сервер запущен в режиме чтения.')
  const method = $('tls-method')
  for (const option of method.options) {
    if (option.value === 'paths') option.disabled = !status.can_set_paths
    if (option.value === 'upload') option.disabled = !status.can_upload
    if (option.value === 'regenerate') option.hidden = cert.source !== 'self-signed'
    if (option.value === 'selfsigned') option.hidden = cert.source === 'self-signed'
  }
  resetCertificate()
}

function updateCertificateMethod() {
  const method = $('tls-method').value
  for (const name of ['upload', 'paths']) {
    const section = $('tls-' + name)
    section.disabled = section.hidden = method !== name
  }
  $('tls-actions').hidden = !method
  tlsForm.classList.toggle('dirty', Boolean(method))
  markTab(tlsForm)
}

function resetCertificate() {
  tlsForm.reset()
  updateCertificateMethod()
}

$('tls-method').onchange = updateCertificateMethod
$('tls-cancel').onclick = resetCertificate
tlsForm.onsubmit = action(async () => {
  const method = $('tls-method').value
  if (!method || server.read_only) return
  let body = {}
  if (method === 'upload') {
    body = new FormData(tlsForm)
    for (const file of body.values()) {
      if (file.size > mib) throw new Error(tr('Файл PEM превышает 1 МиБ.'))
    }
  } else if (method === 'paths') {
    body = {
      cert: $('tls-cert-path').value.trim(),
      key: $('tls-key-path').value.trim(),
    }
  }
  const ok = await ask({
    heading: tr('Заменить сертификат HTTPS?'),
    body: tr('Новые подключения сразу получат другой сертификат. Устройствам может потребоваться повторное подтверждение.'),
    okLabel: tr('Заменить'),
    danger: true,
  })
  if (!ok) return
  const controls = tlsForm.querySelector('fieldset')
  controls.disabled = true
  try {
    const status = await request('/ssl/' + method, body)
    showCertificate(status)
    message(tr('Сертификат обновлён'))
  } finally {
    controls.disabled = false
  }
})

/* Search providers */

function addIndexer(indexer = {}) {
  const group = node('div', 'indexer-card')
  const fields = node('div', 'field-grid three')
  const inputs = {}
  for (const [key, caption] of [
    ['Name', tr('Название')],
    ['Host', tr('Адрес Torznab API')],
    ['Key', tr('Ключ API')],
  ]) {
    const label = node('label', 'field')
    label.append(node('span', '', caption))
    const input = node('input')
    input.value = indexer[key] || ''
    input.type = key === 'Key' ? 'password' : 'text'
    input.autoComplete = 'off'
    input.spellcheck = false
    input.maxLength = key === 'Host' ? 2048 : 512
    input.required = key === 'Host'
    input.disabled = server.read_only
    input.dataset.key = key
    inputs[key] = input
    label.append(input)
    fields.append(label)
  }
  inputs.Host.placeholder = 'https://example.org/1/api'

  const categories = node('div', 'field-grid two')
  categories.toggleAttribute('data-pro', true)
  const categoryLabel = node('label', 'field')
  const mode = node('select')
  for (const [value, text] of [
    ['default', tr('Фильмы и сериалы')],
    ['all', tr('Все категории')],
    ['manual', tr('По номерам')],
  ]) {
    mode.add(new Option(text, value))
  }
  mode.value = indexer.CatType || 'default'
  mode.disabled = server.read_only
  categoryLabel.append(node('span', '', tr('Категории')), mode)
  const custom = node('label', 'field')
  const numbers = node('input')
  numbers.value = indexer.Categories || ''
  numbers.placeholder = '2000,5000'
  numbers.disabled = server.read_only
  custom.append(node('span', '', tr('Номера через запятую')), numbers)
  const updateCategories = () => {
    custom.hidden = mode.value !== 'manual'
    numbers.required = !custom.hidden
  }
  mode.onchange = updateCategories
  updateCategories()
  categories.append(categoryLabel, custom)

  const controls = node('div', 'actions')
  const statusEl = node('span', 'indexer-status')
  statusEl.setAttribute('role', 'status')

  const testBtn = node('button', 'btn small-btn', tr('Проверить'))
  testBtn.type = 'button'
  testBtn.onclick = action(async () => {
    if (!inputs.Host.reportValidity()) return
    testBtn.disabled = true
    statusEl.textContent = tr('Проверяю подключение…')
    try {
      const result = await request('/torznab/test', {
        host: inputs.Host.value.trim(),
        key: inputs.Key.value.trim(),
      })
      statusEl.textContent = result.success ? tr('Подключено') : tr('Ошибка подключения: ') + result.error
    } catch (error) {
      statusEl.textContent = error.message
    } finally {
      testBtn.disabled = false
    }
  })

  const removeBtn = node('button', 'btn ghost small-btn', tr('Убрать'))
  removeBtn.type = 'button'
  removeBtn.disabled = server.read_only
  removeBtn.onclick = () => {
    group.remove()
    updateDraft($('catalogs'))
    $('new-indexer').focus()
  }

  controls.append(testBtn, removeBtn, statusEl)
  group.append(fields, categories, controls)
  group.read = () => ({
    ...indexer,
    Name: inputs.Name.value.trim(),
    Host: inputs.Host.value.trim(),
    Key: inputs.Key.value.trim(),
    CatType: mode.value === 'default' && !indexer.CatType ? '' : mode.value,
    Categories: numbers.value.trim(),
  })
  $('indexers').append(group)
  return inputs
}

$('new-indexer').onclick = () => {
  if ($('indexers').children.length >= 32) return message(tr('Можно настроить до 32 индексаторов'))
  addIndexer().Name.focus()
  updateDraft($('catalogs'))
}

/* GStreamer capabilities and output preview */

function updateGstPreview() {
  const fields = gstForm.elements
  const caps = gstSettings
  const limit = fields.MaxVideoHeight.value + 'p'
  const convert = fields.TranscodeH265.checked || !caps.h265_remux
  const toneMap = fields.HDRToSDR.checked
  const gpu = fields.UseGPU.checked
  const encoderNames = {
    video_toolbox: 'Apple VideoToolbox',
    nvenc: 'NVIDIA NVENC',
    qsv: 'Intel Quick Sync',
    amf: 'AMD AMF',
    vaapi: 'VA-API',
    media_foundation: 'Media Foundation',
    d3d12: 'Direct3D 12',
  }
  const encoder = encoderNames[caps.hardware_encoders?.[0]] || (caps.videotoolbox && 'Apple VideoToolbox')
  const hardware = gpu && fields.HardwareAcceleration.checked && encoder

  $('gst-mode').closest('.gst-preview').classList.toggle('converting', convert || toneMap)
  if (convert || toneMap) {
    $('gst-mode').textContent = tr('HEVC 4K HDR → H.264 до ') + limit
    $('gst-mode-note').textContent = toneMap
      ? tr('Цвета HDR будут адаптированы для экрана SDR.')
      : tr('При преобразовании HDR без адаптации к SDR цвета могут исказиться.')
  } else {
    $('gst-mode').textContent = tr('HEVC 4K HDR в исходном качестве')
    $('gst-mode-note').textContent =
      tr('Если в файле есть индекс ключевых кадров, сервер сохранит разрешение и цвета. Плеер должен поддерживать HEVC.')
  }
  $('gst-original').hidden = !caps.h265_remux || (!convert && !toneMap)
  $('gst-codec-note').textContent =
    tr('Включите конвертацию для кодеков, которые плеер не поддерживает. Для VP8 и AVI без неё нужен прямой поток.')
  if (hardware) {
    $('gst-acceleration').textContent = tr('Для кодирования в H.264 выбран ') + encoder + '.'
  } else if (caps.x264) {
    $('gst-acceleration').textContent = tr('Для кодирования в H.264 выбран x264 на процессоре.')
  } else {
    $('gst-acceleration').textContent = tr('Для кодирования в H.264 включите аппаратный кодировщик.')
  }
  if (toneMap) {
    const device = gpu && fields.GPUToneMapping.checked && caps.gpu_tone_mapping
      ? caps.gpu_tone_mapping
      : tr('процессор')
    $('gst-acceleration').textContent += tr(' Для HDR в SDR используется ') + device + '.'
  }
  fields.GPUToneMapping.disabled = server.read_only || !gpu || !toneMap || !caps.gpu_tone_mapping
  fields.HardwareAcceleration.disabled = server.read_only || !gpu || !encoder
  fields.HardwareDecoding.disabled = server.read_only || !gpu || !caps.videotoolbox_decode
  fields.X264Ultrafast.disabled = server.read_only || !caps.x264
  fields.MpegTS.disabled = server.read_only || !caps.ts_muxer
  const channels = Number(fields.AACChannels.value)
  fields.DownmixCompensation.disabled = server.read_only || (server.role && !server.admin) ||
    !caps.downmix_compensation || (channels !== 1 && channels !== 2)
}

function prepareGst() {
  const caps = gstSettings
  $('gst-version').textContent = caps.version
  const analysis = caps.discoverer
    ? tr('Анализ файлов доступен.')
    : tr('Анализ файлов недоступен.')
  $('gst-runtime-status').textContent = caps.version + '. ' + analysis
  $('gst-runtime-path').textContent = caps.runtime?.worker
    ? tr('Путь к модулю задаётся при запуске сервера через --gst-worker. Сейчас используется ') + caps.runtime.worker
    : tr('Версию и путь к модулю можно проверить в локальной панели на сервере.')
  const fields = gstForm.elements
  $('gst-ts-hint').hidden = !caps.ts_muxer
  $('gst-ts-unavailable').hidden = Boolean(caps.ts_muxer)
  if (!caps.ts_muxer) fields.MpegTS.checked = false
  $('gst-downmix-hint').hidden = !caps.downmix_compensation
  $('gst-downmix-unavailable').hidden = Boolean(caps.downmix_compensation)
  if (!caps.downmix_compensation) fields.DownmixCompensation.checked = false
  for (const option of fields.AACChannels.options) {
    option.disabled = Number(option.value) > 2 && !caps.multichannel_aac
  }
  for (const option of fields.MaxVideoHeight.options) {
    option.disabled = Number(option.value) > caps.max_video_height
  }
}

$('gst-original').onclick = () => {
  gstForm.elements.TranscodeH265.checked = false
  gstForm.elements.HDRToSDR.checked = false
  updateDraft(gstForm)
  gstForm.elements.TranscodeH265.focus()
}

/* Form state and persistence */

function controls(form) {
  return Array.from(form.elements).filter(field => {
    return field.name && !field.hasAttribute('data-fixed') && (server.admin || !field.closest('[data-admin]'))
  })
}

function readForm(form) {
  const values = {}
  for (const field of controls(form)) {
    if (field.type === 'radio') {
      if (field.checked) values[field.name] = field.value === 'true'
    } else if (field.name === 'MDNSInterfaces') {
      values.MDNSInterfaces ??= []
      if (field.checked) values.MDNSInterfaces.push(field.value)
    } else if (field.type === 'checkbox') {
      values[field.name] = field.hasAttribute('data-invert') ? !field.checked : field.checked
    } else if (field.name === 'CacheSize') {
      values[field.name] = Math.round(Number(field.value) * mib)
    } else if (field.type === 'number' || field.hasAttribute('data-number')) {
      values[field.name] = field.value ? Number(field.value) : null
    } else if (form === gstForm && field.name !== 'Source') {
      values[field.name] = Number(field.value)
    } else {
      values[field.name] = field.value.trim()
    }
  }
  if (form === $('waf-settings')) values.protection = firewall.read()
  if (form === $('catalogs')) {
    values.TorznabUrls = Array.from($('indexers').children, group => group.read())
  }
  if (form === $('app-settings')) {
    values.player = $('external-player').value
    if (server.admin) {
      const tmdb = { ...settings.TMDBSettings }
      for (const field of form.querySelectorAll('[data-tmdb]')) {
        tmdb[field.dataset.tmdb] = field.type === 'checkbox' ? field.checked : field.value.trim()
      }
      values.TMDBSettings = tmdb
    }
  }
  return values
}

function fillForm(form, values, remember = true) {
  for (const field of form.elements) {
    if (form === $('waf-settings') && !field.closest('#waf-access, #waf-protection')) continue
    if (field.tagName !== 'FIELDSET' && field !== languageChoice) {
      field.disabled = server.read_only || field.hasAttribute('data-fixed') ||
        (!server.admin && Boolean(server.role || field.closest('[data-admin]')))
    }
  }
  for (const field of controls(form)) {
    const value = values[field.name]
    if (field.name === 'MDNSInterfaces') {
      field.checked = value.includes(field.value)
    } else if (field.type === 'checkbox') {
      field.checked = field.hasAttribute('data-invert') ? !value : Boolean(value)
    } else if (field.type === 'radio') {
      field.checked = field.value === String(value)
    } else {
      field.value = field.name === 'CacheSize' ? value / mib : value ?? ''
    }
  }
  if (form === $('catalogs')) {
    $('indexers').replaceChildren()
    for (const indexer of values.TorznabUrls || []) addIndexer(indexer)
  }
  if (form === $('app-settings')) {
    $('external-player').value = values.player ?? playerChoice
    for (const field of form.querySelectorAll('[data-tmdb]')) {
      const value = values.TMDBSettings?.[field.dataset.tmdb]
      if (field.type === 'checkbox') field.checked = value === true
      else field.value = value || ''
    }
  }
  if (form === $('waf-settings')) {
    firewall.fill(values)
    const warnings = values.warnings || []
    $('waf-warnings').hidden = !warnings.length
    $('waf-warnings').textContent = tr('Пропущено правил при чтении — ') + warnings.length + '.'
  }
  if (form === gstForm) prepareGst()
  if (remember) saved.set(form, readForm(form))
  updateDraft(form)
}

function changes(form) {
  const previous = saved.get(form)
  if (!previous) return {}
  return Object.fromEntries(Object.entries(readForm(form)).filter(([key, value]) => {
    return JSON.stringify(previous[key]) !== JSON.stringify(value)
  }))
}

function markTab(form) {
  const tab = settingsTabs.find(item => selectedPanel(item).contains(form))
  const panel = selectedPanel(tab)
  tab.classList.toggle('changed', panel.matches('.dirty') || Boolean(panel.querySelector('.dirty')))
}

function updateDraft(form) {
  if (!saved.has(form)) return
  syncRanges(form)
  if (form === $('config')) updateCache()
  if (form === $('network-settings')) updateNetwork()
  if (form === $('catalogs')) updateCatalogStatus()
  if (form === gstForm) updateGstPreview()

  const changed = Object.keys(changes(form))
  const dirty = changed.length > 0
  form.classList.toggle('dirty', dirty)
  markTab(form)
  if (form === $('waf-settings')) firewall.toggleDraft()
  const busy = form.hasAttribute('aria-busy')
  const locked = server.read_only || (server.role && !server.admin) || busy
  if (form === storageForm) {
    $('storage-save').disabled = $('storage-cancel').disabled = locked || !dirty
    return
  }
  const footer = actionBars.get(form)
  footer.querySelector('.primary').disabled = locked || !dirty
  footer.querySelector('.cancel').disabled = locked || !dirty
  footer.querySelector('.defaults').disabled = locked
  const hint = footer.querySelector('[role=status]')
  if (busy) hint.textContent = tr('Сохраняем…')
  else if (server.read_only) hint.textContent = tr('Только чтение')
  else if (changed.length === 1 && changed[0] === 'MaxActiveTorrents') {
    hint.textContent = tr('Лимит применится сразу. Текущие просмотры продолжатся.')
  } else if (dirty && (form === $('config') || form === $('network-settings'))) {
    hint.textContent = tr('Изменения могут прервать просмотр.')
  } else if (dirty) hint.textContent = tr('Есть несохранённые изменения')
  else if (form === gstForm) hint.textContent = tr('Изменения применятся при следующем запуске видео.')
  else hint.textContent = ''
}

function restoreForm(form) {
  fillForm(form, saved.get(form), false)
}

function setBusy(form, busy) {
  if (busy) form.setAttribute('aria-busy', 'true')
  else form.removeAttribute('aria-busy')
  for (const fieldset of form.querySelectorAll('fieldset')) fieldset.disabled = busy
  updateDraft(form)
}

async function commit(form, reset = false) {
  if (!saved.has(form) || server.read_only || form.hasAttribute('aria-busy')) return
  const previous = saved.get(form)
  const patch = changes(form)
  if (!reset && !Object.keys(patch).length) return
  setBusy(form, true)
  let result
  let notice = reset ? tr('Настройки сброшены') : tr('Настройки сохранены')
  try {
    if (form === gstForm) {
      await request('/gst/settings', reset ? { action: 'def' } : { action: 'set', config: patch })
      result = (await request('/gst/settings')).config
      notice = reset ? tr('Настройки GStreamer сброшены') : tr('Настройки GStreamer сохранены')
    } else if (form === storageForm) {
      await request('/storage/settings', patch)
      result = await request('/storage/settings')
      notice = tr('Хранилище сохранено')
    } else if (form === $('waf-settings')) {
      const data = reset
        ? {
            whitelist: '',
            blacklist: '',
            referers: '',
            allow_all_players: $('waf-startup-sites').hidden,
            strict_playback: false,
            player_origins: '',
            protection: {},
          }
        : readForm(form)
      if (!reset && previous.protection.journal !== data.protection.journal && data.protection.journal !== 'all') {
        const ok = await ask({
          heading: tr('Сократить журнал?'),
          body: tr('Записи, которые не подходят под новый режим, будут удалены из памяти.'),
          okLabel: tr('Сохранить'),
          danger: true,
        })
        if (!ok) return
      }
      result = await request('/waf?checked=true', data)
    } else {
      const keys = Object.keys(previous)
      const defaults = Object.fromEntries(keys.filter(key => key in defaultSettings).map(key => {
        return [key, defaultSettings[key]]
      }))
      const sets = reset ? defaults : patch
      const player = reset ? '' : sets.player
      delete sets.player
      if (form === $('catalogs') && !reset) {
        const values = readForm(form)
        if (values.EnableTorznabSearch && !values.TorznabUrls.length) {
          message(tr('Укажите адрес индексатора'))
          addIndexer().Host.focus()
          return
        }
      }
      if (Object.keys(sets).length) await request('/settings', { action: 'set', sets })
      if (form === $('app-settings') && player !== undefined) {
        localStorage.setItem('crabserver-player', player)
        playerChoice = player
      }
      result = await request('/settings', { action: 'get' })
    }
    if (previous !== saved.get(form)) return
    if (form === gstForm) gstSettings.config = result
    if (serverForms.includes(form)) settings = result
    if (form === $('app-settings')) configurePosterPickers()
    fillForm(form, result)
    message(notice)
    await refresh()
  } finally {
    setBusy(form, false)
  }
}

for (const form of tabForms) {
  const footer = $('settings-actions').content.firstElementChild.cloneNode(true)
  const reset = footer.querySelector('.defaults')
  const save = footer.querySelector('.primary')
  const cancel = footer.querySelector('.cancel')
  save.setAttribute('form', form.id)
  if (form === $('config')) reset.id = 'reset'
  if (form === gstForm) {
    save.id = 'gst-save'
    reset.id = 'gst-reset'
    footer.querySelector('[role=status]').id = 'gst-save-status'
  }
  if (form === $('waf-settings')) reset.textContent = tr('Сбросить WAF')
  const tab = settingsTabs.find(item => selectedPanel(item).contains(form))
  selectedPanel(tab).append(footer)
  actionBars.set(form, footer)
  cancel.onclick = () => restoreForm(form)
  reset.onclick = action(async () => {
    const waf = form === $('waf-settings')
    const ok = await ask({
      heading: waf ? tr('Сбросить правила WAF?') : tr('Сбросить настройки «') + tab.textContent.trim() + tr('»?'),
      body: waf
        ? tr('Сервер удалит ваши списки и восстановит параметры защиты по умолчанию. Встроенные запреты и временные блокировки сохранятся.')
        : tr('Вернутся исходные значения этой вкладки. Остальные настройки сохранятся.'),
      okLabel: tr('Сбросить'),
      danger: true,
    })
    if (ok) await commit(form, true)
  })
}

$('storage-cancel').onclick = () => restoreForm(storageForm)

for (const form of [...tabForms, storageForm]) {
  form.onsubmit = action(() => commit(form))
  form.oninput = event => {
    const slider = event.target
    if (slider.dataset.for) form.elements[slider.dataset.for].value = slider.value
    updateDraft(form)
  }
  form.addEventListener('change', () => updateDraft(form))
  form.addEventListener('invalid', event => {
    if (event.target.closest('[data-pro]')) {
      $('pro-mode').checked = true
      updateProMode()
    }
  }, true)
}
