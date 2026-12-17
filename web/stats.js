'use strict'

const transferStats = (() => {
  const panel = $('transfer-panel')
  const grid = $('piece-grid')
  const peerList = $('peer-list')
  const table = peerList.querySelector('.peer-table-wrap')
  let pending
  let cache
  let selected = -1

  function resetPeers() {
    table.hidden = true
    $('peer-rows').replaceChildren()
    $('peer-status').hidden = false
    $('peer-status').textContent = tr('Загрузка подключений…')
  }

  function reset() {
    pending?.abort()
    panel.hidden = true
    peerList.open = false
    resetPeers()
    cache = null
    selected = -1
    grid.replaceChildren()
    $('map-body').hidden = true
    $('map-status').hidden = true
  }

  function showPeers(peers) {
    table.hidden = !peers.length
    $('peer-status').hidden = !!peers.length
    $('peer-status').textContent = peers.length ? '' : tr('Сейчас нет подключённых пиров.')
    const body = $('peer-rows')
    for (const [index, peer] of peers.entries()) {
      const row = body.rows[index] || body.insertRow()
      const fields = [
        peer.address, peer.client || tr('Неизвестен'), peer.transport || '—',
        bytes(peer.received), bytes(peer.sent), peer.checked.toLocaleString(panelLocale),
      ]
      fields.forEach((value, i) => {
        const cell = row.cells[i] || row.insertCell()
        if (cell.textContent !== value) cell.textContent = value
      })
    }
    while (body.rows.length > peers.length) body.deleteRow(-1)
  }

  function describe(index) {
    if (!cache) return
    grid.children[selected]?.classList.remove('inspected')
    selected = Math.min(cache.groups.length - 1, index)
    grid.children[selected]?.classList.add('inspected')
    grid.setAttribute('aria-valuenow', String(Math.max(0, selected) + 1))

    let label
    if (selected < 0) {
      label = cache.piece_count.toLocaleString(panelLocale) + ' × ' + bytes(cache.piece_size)
      if (cache.group_size > 1) label += tr(' · В ячейке до ') + cache.group_size + tr(' частей')
      label += tr(' · Занято ') + bytes(cache.reserved)
    } else {
      const first = selected * cache.group_size + 1
      const end = Math.min(first + cache.group_size - 1, cache.piece_count)
      const group = cache.groups[selected]
      label = first === end ? tr('Часть ') + first : tr('Части ') + first + '–' + end
      label += tr(' · Проверено ') + group.ready + tr(' · В работе ') + group.pending
      label += tr(' · Вне кэша ') + (end - first + 1 - group.ready - group.pending)
    }
    $('piece-notes').textContent = label
    grid.setAttribute('aria-valuetext', label)
  }

  function cellFromEvent(event) {
    const index = event.target.dataset.group
    if (index !== undefined) describe(Number(index))
  }

  grid.addEventListener('pointerover', cellFromEvent)
  grid.addEventListener('click', cellFromEvent)
  grid.addEventListener('pointerleave', () => {
    if (document.activeElement !== grid) describe(-1)
  })
  grid.addEventListener('blur', () => describe(-1))
  grid.addEventListener('focus', () => {
    if (selected < 0) describe(0)
  })
  grid.addEventListener('keydown', event => {
    if (!cache) return
    const columns = getComputedStyle(grid).gridTemplateColumns.split(' ').length
    const targets = {
      ArrowLeft: selected - 1,
      ArrowRight: selected + 1,
      ArrowUp: selected - columns,
      ArrowDown: selected + columns,
      Home: 0,
      End: cache.groups.length - 1,
    }
    if (!Object.hasOwn(targets, event.key)) return
    event.preventDefault()
    describe(Math.max(0, targets[event.key]))
  })

  function showMap(data) {
    cache = data.cache
    $('map-body').hidden = !cache
    $('map-status').hidden = !!cache
    if (!cache) {
      $('map-status').textContent = tr('Карта появится после начала загрузки.')
      return
    }
    $('cache-ready').textContent = bytes(cache.verified)
    $('cache-limit').textContent = tr('из ') + bytes(cache.capacity)
    if (grid.childElementCount !== cache.groups.length) {
      grid.replaceChildren(...cache.groups.map((group, index) => {
        const cell = node('span')
        cell.dataset.group = String(index)
        cell.setAttribute('aria-hidden', 'true')
        return cell
      }))
      grid.setAttribute('aria-valuemax', String(cache.groups.length))
    }

    const markers = new Map()
    const positions = data.readers.map(reader => {
      const index = Math.floor(reader.first_piece / cache.group_size)
      const type = reader.preload ? 'preload' : 'reading'
      if (!markers.has(index) || !reader.preload) markers.set(index, type)
      const label = reader.preload ? tr('Предзагрузка') : tr('Чтение')
      const detail = label + tr(' с ') + bytes(reader.offset) + tr(' · Впереди без разрывов ') + bytes(reader.buffered)
      return node('li', type, detail)
    })
    $('read-positions').replaceChildren(...positions)
    cache.groups.forEach((group, index) => {
      const cell = grid.children[index]
      const classes = []
      if (group.ready) classes.push('ready')
      if (group.pending) classes.push('pending')
      if (markers.has(index)) classes.push(markers.get(index))
      if (index === selected) classes.push('inspected')
      const className = classes.join(' ')
      if (cell.className !== className) cell.className = className
    })
    describe(selected)
  }

  async function loadMap(hash, id) {
    pending?.abort()
    const controller = new AbortController()
    pending = controller
    const peers = server.admin && peerList.open
    try {
      const report = await request('/cache', { action: 'stats', hash, peers }, controller.signal)
      if (controller.signal.aborted || generation !== id) return
      showMap(report)
      if (peers && peerList.open) showPeers(report.peers)
    } catch (error) {
      if (controller.signal.aborted || generation !== id) return
      $('map-body').hidden = true
      $('map-status').hidden = false
      $('map-status').textContent = tr('Не удалось обновить статистику. Повторяем запрос…')
      resetPeers()
    }
  }

  function update(item, id) {
    panel.hidden = false
    $('rx-speed').textContent = bytes(item.download_speed) + tr('/с')
    $('rx-volume').textContent = tr('Принято ') + bytes(item.bytes_read_data)
    $('tx-speed').textContent = bytes(item.upload_speed) + tr('/с')
    $('tx-volume').textContent = tr('Отдано ') + bytes(item.bytes_written_data)
    $('peer-count').textContent = item.active_peers + tr(' из ') + item.total_peers
    $('peer-seeds').textContent = tr('Сидов ') + item.connected_seeders
    $('peer-queue').textContent = tr('В очереди ') + item.pending_peers + tr(' · Подключаются ') + item.half_open_peers
    $('cache-ready').textContent = bytes(item.loaded_size)
    if (!cache) $('cache-limit').textContent = tr('Проверено')
    peerList.hidden = !server.admin
    if (!server.admin) {
      peerList.open = false
      resetPeers()
    }
    if (!document.hidden) loadMap(item.hash, id)
  }

  peerList.addEventListener('toggle', () => {
    if (!peerList.open) resetPeers()
    if (!panel.hidden && !document.hidden && current) loadMap(current.hash, generation)
  })
  document.addEventListener('visibilitychange', () => {
    if (document.hidden) pending?.abort()
  })
  return { update, reset }
})()
