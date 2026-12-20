'use strict'

const serverUpdates = (() => {
  const releases = 'https://github.com/Sheinices/CrabServer/releases/'
  const laterKey = 'crabserver.update.later'
  let state = null
  let inFlight = false
  let nextCheck = 0
  let nextStatus = 0
  let restartUntil = 0
  let timer = 0
  let enabled = false
  let dismissed = null
  let pageVersion = null

  try {
    dismissed = JSON.parse(localStorage.getItem(laterKey))
  } catch {
    // Browsers that disallow storage can still dismiss this session's notice.
  }

  function restarting() {
    return restartUntil > Date.now()
  }

  function summary(info) {
    const size = bytes(info.size)
    const title = tr('Доступен CrabServer {version}').replace('{version}', info.latest)
    const version = tr('Установлена версия {version}').replace('{version}', info.current)
    const errors = {
      check: tr('Не удалось проверить обновления на GitHub.'),
      download: tr('Не удалось загрузить архив или сохранить его на диск.'),
      verify: tr('Архив или новая сборка не прошли проверку.'),
      install: tr('Не удалось перезапустить службу. Проверьте журнал обновления на сервере.'),
      restored: tr('Новая версия не запустилась. Восстановлена предыдущая версия.'),
    }
    if (info.error) return [errors[info.error] || tr('Не удалось обновить сервер.'), version]
    switch (info.phase) {
      case 'checking':
        return [tr('Проверяем обновления…'), version]
      case 'downloading':
        return [tr('Загружаем обновление…'), bytes(info.received) + ' / ' + size]
      case 'verifying':
        return [tr('Проверяем архив и версию…'), info.archive]
      case 'waiting':
        return [
          tr('Обновление готово к установке'),
          tr('Сервер перезапустится после просмотра и минуты без запросов к видео.'),
        ]
      case 'restarting':
        return [tr('Перезапускаем сервер…'), tr('Панель подключится автоматически.')]
    }
    if (info.available) {
      if (info.installable) return [title, version + ' · ' + size]
      if (info.blocked === 'setup') {
        return [title, tr('Для обновления из панели нужен systemd на хосте. Запустите мастер Linux с --configure.')]
      }
      if (info.blocked === 'local') {
        return [title, tr('Откройте панель по локальному адресу на компьютере с CrabServer.')]
      }
      return [title, tr('Обновите сервер тем же способом, которым его установили.')]
    }
    if (!info.checked_at) return [tr('Обновление сервера'), version]
    const checked = new Date(info.checked_at * 1000).toLocaleString(panelLocale, {
      dateStyle: 'short',
      timeStyle: 'short',
    })
    return [tr('Установлена актуальная версия'), tr('Последняя проверка') + ' · ' + checked]
  }

  function render() {
    const show = enabled && state !== null
    $('update-panel').hidden = !show
    $('update-banner').hidden = true
    $('update-badge').hidden = true
    if (!show) return
    const info = state
    const idle = info.phase === 'idle'
    const ready = idle && info.available && info.error !== 'check'
    const canInstall = ready && info.installable
    const [heading, note] = summary(info)
    $('update-panel').toggleAttribute('data-error', !!info.error)
    $('update-title').textContent = heading
    $('update-note').textContent = note
    $('update-check').hidden = !idle
    $('update-check').disabled = inFlight
    $('update-install').hidden = !canInstall
    $('update-install').disabled = inFlight
    $('update-cancel').hidden = !info.installable || !['downloading', 'verifying', 'waiting'].includes(info.phase)
    $('update-cancel').disabled = inFlight
    $('update-progress').hidden = info.phase !== 'downloading'
    $('update-progress').value = info.size ? (100 * info.received) / info.size : 0
    $('update-release').hidden = !idle || (!info.available && !info.error)
    $('update-help').hidden = !idle || (!info.error && (!info.available || info.installable))
    $('update-help').href = info.blocked === 'setup' || info.error === 'install'
      ? '/docs/#install--обновление-из-панели'
      : '/docs/#administration--обновление'
    $('update-release').href = releases + (info.tag ? 'tag/' + encodeURIComponent(info.tag) : 'latest')

    if (info.available) {
      $('update-badge').textContent = 'v' + info.latest
      $('update-badge').hidden = false
    }
    if (routeState.view !== 'library' || info.phase === 'checking' || info.error === 'check') return
    const later = dismissed && dismissed.version === info.latest && dismissed.until > Date.now()
    if (idle && ((!ready && !info.error) || later)) return

    $('update-banner-title').textContent = heading
    $('update-banner-note').textContent = note
    $('update-now').hidden = !canInstall
    $('update-now').disabled = inFlight
    $('update-later').hidden = !idle
    $('update-details').hidden = canInstall || info.phase === 'restarting'
    $('update-banner').hidden = false
  }

  async function send(body) {
    if (inFlight || !enabled) return
    inFlight = true
    clearTimeout(timer)
    render()
    try {
      const info = await request('/updates', body)
      if (!enabled) return
      if (info.phase === 'restarting' && !restartUntil) restartUntil = Date.now() + 60000
      if (info.phase === 'idle') restartUntil = 0
      if (body && body.manual && info.phase === 'idle') message(tr('Проверка уже выполнялась в последнюю минуту.'))
      if (body && body.action === 'cancel') message(tr('Обновление отменено'))
      state = info
      nextStatus = Date.now() + 60000
    } catch (error) {
      if (!restarting() && body && (body.manual || body.action !== 'check')) message(error.message)
      nextStatus = Date.now() + 15000
    } finally {
      inFlight = false
      render()
      if (enabled && state && state.phase !== 'idle') {
        timer = setTimeout(() => send(), state.phase === 'waiting' ? 1500 : 750)
      }
    }
  }

  function sync(info) {
    enabled = info.admin && info.updates
    if (!enabled) {
      clearTimeout(timer)
      state = null
      nextCheck = 0
      restartUntil = 0
      render()
      return
    }
    if (pageVersion && pageVersion !== info.version) {
      state = null
      restartUntil = 0
      nextCheck = 0
      if (!document.querySelector('form.dirty')) {
        location.reload()
        return
      }
      message(tr('Версия сервера изменилась. Обновите страницу после сохранения настроек.'))
    }
    pageVersion = info.version
    render()
    if (inFlight || (state && state.phase !== 'idle')) return
    if (Date.now() >= nextCheck) {
      nextCheck = Date.now() + 15 * 60000
      send({ action: 'check' })
    } else if (Date.now() >= nextStatus) {
      send()
    }
  }

  async function confirmInstall() {
    const version = state.latest
    const details = state.archive + ' · ' + bytes(state.size)
    const ok = await ask({
      heading: tr('Обновить CrabServer до {version}?').replace('{version}', version),
      body: details + '. ' + tr('Сервер сверит SHA-256 и перезапустится после просмотра. Библиотека и настройки сохранятся.'),
      okLabel: tr('Обновить сервер'),
    })
    if (ok) {
      dismissed = null
      await send({ action: 'install', version })
    }
  }

  $('update-check').onclick = () => send({ action: 'check', manual: true })
  $('update-now').onclick = confirmInstall
  $('update-install').onclick = confirmInstall
  $('update-cancel').onclick = () => send({ action: 'cancel' })
  $('update-later').onclick = () => {
    dismissed = { version: state.latest, until: Date.now() + 86400000 }
    try {
      localStorage.setItem(laterKey, JSON.stringify(dismissed))
    } catch {
      // The in-memory preference remains valid until the tab closes.
    }
    render()
  }
  return { sync, restarting }
})()
