'use strict'

let player
let hlsLibrary

function loadHls() {
  if (window.Hls) return Promise.resolve(window.Hls)
  if (hlsLibrary) return hlsLibrary
  hlsLibrary = new Promise((resolve, reject) => {
    const script = document.createElement('script')
    script.src = '/hls.min.js'
    script.onload = () => resolve(window.Hls)
    script.onerror = () => {
      hlsLibrary = null
      script.remove()
      reject(new Error(tr('Не удалось загрузить hls.js с сервера.')))
    }
    document.head.append(script)
  })
  return hlsLibrary
}

function playbackId() {
  const values = crypto.getRandomValues(new Uint32Array(4))
  return 'web-' + Array.from(values, n => n.toString(16).padStart(8, '0')).join('')
}

function savePosition(session, force = false) {
  const { video, hash, file } = session
  if (!settings?.TrackTimecode || server.read_only || !session.ready || video.seeking) return
  const timecode = Math.floor(video.currentTime)
  if (!Number.isFinite(timecode) || timecode === session.last) return
  if (!force && Math.abs(timecode - session.last) < 10) return
  session.last = timecode
  viewed.set(file.id, timecode)
  request('/viewed', { action: 'set', hash, file_index: file.id, timecode }).catch(error => {
    if (player === session) message(error.message)
  })
}

function stopPlayer() {
  const old = player
  if (!old) return
  savePosition(old, true)
  player = null
  old.controller.abort()
  old.castChannel?.close()
  clearInterval(old.keepAlive)
  old.hls?.destroy()
  const video = old.video
  video.pause()
  video.removeAttribute('src')
  video.replaceChildren()
  video.load()
  $('player').hidden = true
  if (old.id) {
    // The full ID includes a random suffix unique to this player instance.
    fetch('/gst/remove?hash=' + old.id, { cache: 'no-store', keepalive: true }).catch(() => {})
  }
}

function showProblem(session, reason) {
  if (player !== session) return
  session.failed = true
  clearInterval(session.keepAlive)
  $('playback-status').textContent = ''
  $('playback-error').hidden = false
  $('playback-reason').textContent = reason
}

function playerStatus(session) {
  if (player !== session || session.failed) return
  const { video, method, toneMap } = session
  const parts = []
  if (video.videoWidth) parts.push(video.videoWidth + ' × ' + video.videoHeight)
  if (method?.startsWith('copy-')) parts.push(tr('Исходное видео · ') + method.slice(5).toUpperCase())
  else if (method) parts.push('H.264 · ' + method)
  if (toneMap) parts.push(tr('HDR в SDR'))
  if (!session.ready) {
    const probing = session.mode === 'hls' && !session.id
    parts.push(probing ? tr('Проверка дорожек…') : tr('Подготовка потока…'))
  } else if (session.waiting) {
    parts.push(tr('Буферизация…'))
  }
  if ((!session.ready || session.waiting) && current?.hash === session.hash) {
    parts.push('↓ ' + bytes(current.download_speed) + tr('/с'))
    parts.push(tr('Пиров: ') + (current.active_peers || 0))
  }
  $('playback-status').textContent = parts.join(' · ')
}

function subtitleOptions(session, tracks) {
  if (player !== session) return
  const list = $('subtitle-track')
  list.replaceChildren(new Option(tr('Выключены'), '-1'))
  tracks.forEach((track, i) => {
    const label = track.name || track.label || track.lang || track.language || tr('Дорожка ') + (i + 1)
    list.add(new Option(label, String(i)))
  })
  $('sub-field').hidden = !tracks.length
  if (session.subtitle < tracks.length) {
    list.value = String(session.subtitle)
    applySubtitle(session)
  }
}

function applySubtitle(session) {
  if (session.hls) {
    session.hls.subtitleTrack = session.subtitle
    session.hls.subtitleDisplay = session.subtitle >= 0
  } else {
    Array.from(session.video.textTracks).forEach((track, index) => {
      track.mode = index === session.subtitle ? 'showing' : 'disabled'
    })
  }
}

function showAudio(session, info) {
  const audio = info.Tracks.filter(track => track.Type === 'audio')
  const select = $('audio-track')
  select.replaceChildren()
  audio.forEach((track, index) => {
    const title = track.Title || track.Language || tr('Дорожка ') + (index + 1)
    const details = [title, track.Codec.toUpperCase()]
    if (track.Channels) details.push(track.Channels + tr(' кан.'))
    select.add(new Option(details.join(' · '), String(index)))
  })
  select.value = String(session.audio)
  select.disabled = audio.length < 2
  $('audio-field').hidden = !audio.length
}

function attachHls(session, Hls) {
  const { video, position, source } = session
  const defaults = Hls.DefaultConfig
  const hls = new Hls({
    enableWorker: false,
    startPosition: position,
    maxBufferLength: 12,
    maxMaxBufferLength: 18,
    backBufferLength: 12,
    // A cold seek can wait for peers before the first fragment is available.
    fragLoadPolicy: {
      default: { ...defaults.fragLoadPolicy.default, maxTimeToFirstByteMs: 45000 },
    },
  })
  session.hls = hls
  hls.on(Hls.Events.MANIFEST_LOADED, (_, data) => {
    const headers = data.networkDetails
    session.method = headers?.getResponseHeader?.('x-crabserver-video')
    session.toneMap = headers?.getResponseHeader?.('x-crabserver-tone-map')
    playerStatus(session)
  })
  hls.on(Hls.Events.SUBTITLE_TRACKS_UPDATED, (_, data) => {
    // hls.js applies the manifest default after emitting this event.
    // Restore the user's selection once it has created the new tracks.
    queueMicrotask(() => subtitleOptions(session, data.subtitleTracks))
  })
  hls.on(Hls.Events.SUBTITLE_TRACK_SWITCH, (_, data) => {
    if (player !== session) return
    session.subtitle = data.id
    $('subtitle-track').value = String(data.id)
  })
  hls.on(Hls.Events.ERROR, (_, failure) => {
    if (player !== session || !failure.fatal) return
    const reason = failure.type === Hls.ErrorTypes.NETWORK_ERROR
      ? tr('Не удалось получить сегмент HLS. Проверьте подключение к пирам и запас в кэше.')
      : tr('Браузер не смог открыть этот поток. Проверьте поддержку кодека или выберите прямой поток.')
    showProblem(session, reason + ' (' + failure.details + ')')
  })
  hls.loadSource(source)
  hls.attachMedia(video)
}

async function startHls(session) {
  const { hash, file, controller, audio, video } = session
  const probe = '/gst/' + hash + '/probe?index=' + file.id
  const [info, Hls] = await Promise.all([request(probe, undefined, controller.signal), loadHls()])
  if (player !== session) return
  showAudio(session, info)
  if (session.position >= info.DurationNS / 1e9 - 5 && session.resume) session.position = 0

  const sid = playbackId()
  const master = '/gst/' + hash + '/master.m3u8?index=' + file.id + '&audio=' + audio
  session.source = master + '&sid=' + sid
  session.share = master + '&sid=' + playbackId()
  session.id = hash + '.' + sid
  if (Hls.isSupported()) {
    attachHls(session, Hls)
  } else if (video.canPlayType('application/vnd.apple.mpegurl')) {
    video.src = session.source
  } else {
    throw new Error(tr('В этом браузере нет поддержки HLS. Выберите прямой поток.'))
  }
  session.keepAlive = setInterval(async () => {
    if (!session.ready || video.ended) return
    try {
      const response = await fetch('/gst/' + session.id + '/heartbeat', {
        method: 'HEAD',
        signal: controller.signal,
        cache: 'no-store',
      })
      if (response.status === 404) showProblem(session, tr('Сеанс завершён. Откройте поток повторно.'))
    } catch {
      // A temporary disconnect can recover while buffered video is playing.
    }
  }, 10000)
}

async function startDirect(session) {
  const { video, hash, file, controller } = session
  video.src = session.source
  if (session.audioOnly) return
  try {
    const tracks = await request('/subs/' + hash + '/' + file.id, undefined, controller.signal)
    if (player !== session) return
    for (const track of tracks) {
      const element = node('track')
      element.kind = 'subtitles'
      element.label = track.title || track.name
      element.srclang = track.lang || 'und'
      element.src = track.url
      video.append(element)
    }
  } catch {
    if (player === session) message(tr('Список субтитров недоступен'))
  }
}

function observeVideo(session) {
  const { video, controller } = session
  const on = (target, name, handler) => target.addEventListener(name, handler, { signal: controller.signal })
  on(video, 'error', () => {
    if (session.failed) return
    const hint = session.mode === 'direct' && server.hls
      ? tr('Попробуйте HLS.')
      : tr('Проверьте кодек и подключение к пирам.')
    showProblem(session, tr('Не удалось воспроизвести файл. ') + hint)
  })
  on(video, 'loadedmetadata', () => {
    if (session.position && !session.hls) {
      if (session.resume && session.position >= video.duration - 5) session.position = 0
      else video.currentTime = session.position
    }
    playerStatus(session)
  })
  on(video, 'resize', () => playerStatus(session))
  on(video, 'timeupdate', () => savePosition(session))
  on(video, 'pause', () => savePosition(session, true))
  on(video, 'ended', () => savePosition(session, true))
  on(video, 'waiting', () => {
    session.waiting = true
    playerStatus(session)
  })
  on(video, 'playing', () => {
    session.waiting = false
    playerStatus(session)
  })

  // Wait for the restored frame before play(). WebKit can otherwise
  // acknowledge playback while the clock is still stuck on the first seek.
  const resume = () => {
    if (session.ready || session.failed || video.readyState < 2 || video.seeking) return
    if (session.position > 0 && Math.abs(video.currentTime - session.position) > 0.5) return
    session.ready = true
    session.waiting = false
    viewed.set(session.file.id, Math.floor(video.currentTime))
    drawFiles()
    playerStatus(session)
    if (!session.autoplay) return
    video.play().catch(error => {
      if (player !== session || error.name === 'AbortError') return
      if (error.name === 'NotAllowedError') {
        $('playback-status').textContent = tr('Нажмите кнопку воспроизведения в плеере.')
      } else {
        showProblem(session, tr('Браузер не смог запустить видео.'))
      }
    })
  }
  for (const event of ['loadeddata', 'seeked', 'canplay', 'timeupdate']) on(video, event, resume)
  on(video.textTracks, 'addtrack', () => {
    if (!session.hls) subtitleOptions(session, Array.from(video.textTracks))
  })
  on(video.textTracks, 'change', () => {
    if (session.hls) return
    session.subtitle = Array.from(video.textTracks).findIndex(track => track.mode === 'showing')
    $('subtitle-track').value = String(session.subtitle)
  })
}

async function play(file, url, options = {}) {
  stopPlayer()
  const previous = $('video')
  const video = previous.cloneNode(false)
  video.volume = previous.volume
  video.muted = previous.muted
  video.playbackRate = previous.playbackRate
  previous.replaceWith(video)

  const audioOnly = /\.(ogg|oga|mp3|wav|flac|m4a|aac|opus)$/i.test(file.path)
  const canHls = server.hls && !audioOnly
  const mode = options.mode || (canHls ? 'hls' : 'direct')
  const resume = settings?.TrackTimecode ? (viewed.get(file.id) || 0) : 0
  const session = {
    video,
    file,
    mode,
    audioOnly,
    hash: current.hash,
    controller: new AbortController(),
    source: url,
    share: url,
    audio: options.audio ?? 0,
    subtitle: options.subtitle ?? -1,
    position: options.position ?? resume,
    last: resume,
    resume: options.position === undefined,
    autoplay: options.autoplay ?? true,
  }
  player = session
  $('player').hidden = false
  $('mode-field').hidden = !canHls
  $('stream-mode').options[0].text = server.gst ? 'HLS · GStreamer' : 'HLS · FFmpeg'
  $('stream-mode').value = mode
  $('audio-field').hidden = true
  $('sub-field').hidden = true
  $('playback-error').hidden = true
  $('send-cast').hidden = !server.cast || !window.isSecureContext || !window.BroadcastChannel
  $('copy-playback').disabled = mode === 'hls'
  $('playing').textContent = file.path.split('/').pop()
  playerStatus(session)
  if (session.resume) {
    $('player').scrollIntoView({ block: 'start' })
    video.focus({ preventScroll: true })
  }
  observeVideo(session)
  try {
    if (mode === 'hls') await startHls(session)
    else await startDirect(session)
    if (player === session) $('copy-playback').disabled = false
  } catch (error) {
    if (player === session) showProblem(session, tr('Не удалось открыть поток. ') + error.message)
  }
}

function restartPlayer(change) {
  if (!player) return
  const { video, file, mode, audio, subtitle, ready, position, autoplay } = player
  return play(file, streamUrl(file), {
    position: ready ? video.currentTime : position,
    autoplay: ready ? !video.paused : autoplay,
    audio,
    subtitle,
    mode,
    ...change,
  })
}

$('stream-mode').onchange = event => restartPlayer({ mode: event.target.value, subtitle: -1 })
$('audio-track').onchange = event => restartPlayer({ audio: Number(event.target.value) })
$('subtitle-track').onchange = event => {
  player.subtitle = Number(event.target.value)
  applySubtitle(player)
}
$('close-player').onclick = stopPlayer
$('playback-retry').onclick = () => restartPlayer({ autoplay: true })
$('copy-playback').onclick = action(() => copy(location.origin + player.share, tr('Ссылка скопирована')))
$('send-cast').onclick = () => {
  const session = player
  session.castChannel?.close()
  const key = playbackId()
  const channel = new BroadcastChannel(key)
  session.castChannel = channel
  channel.onmessage = event => {
    if (player !== session) return
    if (event.data === 'ready') {
      channel.postMessage({
        hash: session.hash,
        index: session.file.id,
        audio: session.audio,
        title: $('playing').textContent,
        hls: session.mode === 'hls',
        lan: serverOrigin().lan,
        position: session.video.currentTime || session.position,
      })
    } else if (event.data === 'playing') {
      session.video.pause()
      channel.close()
    }
  }
  window.open('/cast.html#' + key, '_blank', 'noopener,noreferrer,width=540,height=460')
}
window.addEventListener('pagehide', stopPlayer)
