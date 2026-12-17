'use strict'

const element = id => document.getElementById(id)
function statusText(text) {
  element('cast-status').textContent = text
}

const button = element('cast-start')
const position = element('cast-position')
const remote = element('cast-remote')
const key = location.hash.slice(1)
let source
let channel
let context
let receiver
let controls
let owned
let seeking = false

function displayTime(time) {
  const value = Math.max(0, Math.floor(time || 0))
  const seconds = String(value % 60).padStart(2, '0')
  return Math.floor(value / 60) + ':' + seconds
}

function mimeType() {
  if (source.hls) return 'application/x-mpegURL'
  const extension = source.title.split('.').pop().toLowerCase()
  const supported = {
    mp4: 'video/mp4',
    m4v: 'video/mp4',
    webm: 'video/webm',
    ogv: 'video/ogg',
    mp3: 'audio/mpeg',
    m4a: 'audio/mp4',
    flac: 'audio/flac',
    wav: 'audio/wav',
    ogg: 'audio/ogg',
  }
  return supported[extension]
}

function prepare() {
  element('cast-title').textContent = source.title
  if (!mimeType()) {
    statusText(tr('Для этого формата выберите поток HLS в плеере.'))
    return
  }
  statusText(tr('Подключение к Google Cast…'))
  const timer = setTimeout(() => statusText(tr('Сервис Google Cast не отвечает.')), 15000)
  window.__onGCastApiAvailable = available => {
    clearTimeout(timer)
    if (!available || !window.cast?.framework || !window.chrome?.cast) {
      statusText(tr('Google Cast недоступен. Откройте плеер в поддерживаемом браузере.'))
      return
    }
    const framework = window.cast.framework
    const api = window.chrome.cast
    context = framework.CastContext.getInstance()
    context.setOptions({
      receiverApplicationId: api.media.DEFAULT_MEDIA_RECEIVER_APP_ID,
      autoJoinPolicy: api.AutoJoinPolicy.PAGE_SCOPED,
    })
    receiver = new framework.RemotePlayer()
    controls = new framework.RemotePlayerController(receiver)
    controls.addEventListener(framework.RemotePlayerEventType.ANY_CHANGE, update)
    context.addEventListener(framework.CastContextEventType.SESSION_STATE_CHANGED, update)
    button.disabled = false
    statusText(tr('Выберите телевизор в той же сети, что и CrabServer.'))
  }
  const sdk = document.createElement('script')
  sdk.src = 'https://www.gstatic.com/cv/js/sender/v1/cast_sender.js?loadCastFramework=1'
  sdk.onerror = () => {
    clearTimeout(timer)
    statusText(tr('Не удалось загрузить Google Cast. Проверьте подключение к интернету.'))
  }
  document.head.append(sdk)
}

function ownsSession() {
  const session = context?.getCurrentSession()
  const media = session?.getMediaSession()
  return Boolean(
    owned &&
      session === owned.session &&
      media?.mediaSessionId === owned.mediaId &&
      media?.media?.contentId === owned.url,
  )
}

function release(id) {
  fetch('/cast/close/' + id, { method: 'POST', keepalive: true }).catch(() => {})
}

function finish() {
  if (owned) release(owned.id)
  owned = null
  remote.hidden = true
  button.hidden = false
  statusText(tr('Управление трансляцией завершено.'))
}

function update() {
  if (!owned) return
  if (!ownsSession()) return finish()
  const duration = receiver.duration || 0
  element('cast-time').textContent = displayTime(receiver.currentTime) + ' / ' + displayTime(duration)
  element('cast-toggle').textContent = receiver.isPaused ? tr('Продолжить') : tr('Пауза')
  element('cast-toggle').disabled = !receiver.canPause
  position.disabled = !receiver.canSeek || !duration
  position.max = String(Math.ceil(duration))
  if (!seeking) position.value = String(Math.floor(receiver.currentTime || 0))
}

function receiverUrl(grant) {
  const base = new URL(grant.base)
  const local = ['127.0.0.1', 'localhost', '[::1]', '0.0.0.0', '[::]']
  if (local.includes(base.hostname) && source.lan) {
    base.hostname = source.lan.includes(':') ? '[' + source.lan + ']' : source.lan
  }
  if (local.includes(base.hostname) || base.username || base.password) {
    throw new Error(tr('Для трансляции серверу нужен доступный телевизору адрес в локальной сети.'))
  }
  return base.href.replace(/\/$/, '') + grant.path
}

async function start() {
  button.disabled = true
  let grant
  try {
    await context.requestSession()
    const session = context.getCurrentSession()
    if (!session) throw new Error(tr('Устройство не выбрано.'))
    statusText(tr('Подготовка потока…'))
    const { hash, index, audio, hls, title } = source
    const response = await fetch('/cast/open', {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ hash, index, audio, hls }),
    })
    if (!response.ok) throw new Error(tr('Не удалось открыть сеанс на сервере.'))
    grant = await response.json()
    const url = receiverUrl(grant)
    const api = window.chrome.cast.media
    const media = new api.MediaInfo(url, mimeType())
    media.metadata = new api.GenericMediaMetadata()
    media.metadata.title = title
    if (hls) {
      media.hlsSegmentFormat = api.HlsSegmentFormat.FMP4
      media.hlsVideoSegmentFormat = api.HlsVideoSegmentFormat.FMP4
    }
    const request = new api.LoadRequest(media)
    request.currentTime = source.position
    request.autoplay = true
    if (session !== context.getCurrentSession()) throw new Error(tr('Устройство отключено.'))
    const previous = session.getMediaSession()?.mediaSessionId
    await session.loadMedia(request)
    // LOAD can resolve before the SDK has delivered the new media status.
    for (let attempt = 0; attempt < 150 && context.getCurrentSession() === session; attempt++) {
      const current = session.getMediaSession()
      if (current?.media?.contentId === url && current.mediaSessionId !== previous) {
        owned = { session, url, mediaId: current.mediaSessionId, id: grant.id }
        channel.postMessage('playing')
        statusText(tr('Трансляция на ') + session.getCastDevice().friendlyName)
        button.hidden = true
        remote.hidden = false
        update()
        return
      }
      await new Promise(resolve => setTimeout(resolve, 100))
    }
    throw new Error(tr('Телевизор не подтвердил запуск потока.'))
  } catch (error) {
    if (grant) release(grant.id)
    statusText(error.message || tr('Трансляция отменена или устройство недоступно.'))
  } finally {
    button.disabled = false
  }
}

button.onclick = start
element('cast-toggle').onclick = () => {
  if (ownsSession()) controls.playOrPause()
}
element('cast-stop').onclick = () => {
  if (ownsSession()) context.endCurrentSession(true)
  finish()
}
position.oninput = () => {
  seeking = true
}
position.onchange = () => {
  seeking = false
  if (ownsSession() && receiver.canSeek) {
    receiver.currentTime = Number(position.value)
    controls.seek()
  }
}

if (/^web-[0-9a-f]{32}$/.test(key) && window.BroadcastChannel && window.isSecureContext) {
  history.replaceState(null, '', location.pathname)
  channel = new BroadcastChannel(key)
  const timer = setTimeout(() => statusText(tr('Откройте Google Cast из плеера CrabServer.')), 5000)
  channel.onmessage = event => {
    if (source || !event.data?.hash) return
    clearTimeout(timer)
    source = event.data
    prepare()
  }
  channel.postMessage('ready')
} else {
  statusText(tr('Откройте Google Cast из плеера CrabServer.'))
}
