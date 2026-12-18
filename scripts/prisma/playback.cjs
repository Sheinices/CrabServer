// Executed inside an isolated browser page by Playwright.
module.exports = async function playback({ magnet, mode, auth, uhd, shared }) {
  const { Torserver, TorrentWasm, preload, fetchTorrent, bufferPercent } = window.client
  const headers = auth ? { Authorization: 'Basic ' + btoa('player:' + auth) } : {}

  function check(condition, message) {
    if (!condition) throw new Error(message)
  }

  function bounded(task, description) {
    let timer
    const timeout = new Promise((resolve, reject) => {
      timer = setTimeout(() => reject(new Error(description + ' timed out')), 20000)
    })
    return Promise.race([task, timeout]).finally(() => clearTimeout(timer))
  }

  function call(method, ...args) {
    return bounded(
      new Promise((resolve, reject) => {
        Torserver[method](...args, resolve, error => {
          reject(new Error(method + ' failed: ' + String(error?.decode_error || error)))
        })
      }),
      method,
    )
  }

  let playbackError
  async function waitFor(condition, description) {
    const start = performance.now()
    while (!condition()) {
      if (playbackError) throw new Error(playbackError)
      if (performance.now() - start >= 20000) {
        const buffered = Array.from({ length: video.buffered.length }, (_, index) => {
          return [video.buffered.start(index), video.buffered.end(index)]
        })
        const state = {
          time: video.currentTime,
          ready: video.readyState,
          paused: video.paused,
          seeking: video.seeking,
          error: video.error?.message,
          frames: video.getVideoPlaybackQuality?.().totalVideoFrames,
          buffered,
        }
        throw new Error(description + ' timed out ' + JSON.stringify(state))
      }
      await new Promise(resolve => setTimeout(resolve, 75))
    }
  }

  async function openDirect(url, file) {
    check(url.endsWith('&preload'), 'Expected a preload URL')
    await bounded(new Promise(resolve => preload({ url }, resolve)), 'preload')
    const cache = await call('cache', hash)
    check(bufferPercent(cache) === '100%', 'Preload window is incomplete')
    const stream = Torserver.toPlayUrl(url)
    check(stream.endsWith('&play'), 'Expected a playback URL')

    async function read(start, end) {
      const range = 'bytes=' + start + '-' + end
      const response = await fetchTorrent(stream, { headers: { ...headers, Range: range } })
      check(response.status === 206, 'Wrong status for ' + range)
      const content = 'bytes ' + start + '-' + end + '/' + file.length
      check(response.headers.get('Content-Range') === content, 'Wrong Content-Range')
      return Array.from(new Uint8Array(await response.arrayBuffer()))
    }
    const ends = await Promise.all([read(0, 4095), read(file.length - 4096, file.length - 1)])
    return { stream, ends }
  }

  async function checkWasm(stream) {
    const media = { torrent_hash: hash, url: stream }
    check(TorrentWasm.forTorrent(media, stream).reason === '', 'Unexpected player selection')
    check(TorrentWasm.useMediaSource(), 'MSE is unavailable')
    const ready = await bounded(new Promise(resolve => TorrentWasm.prepareMediaSource(resolve)), 'MSE assets')
    check(ready, 'Could not load MSE scripts')
    const video = TorrentWasm.createMediaSource(media, stream)
    document.body.replaceChildren(video)
    video.muted = true
    video.addEventListener('torrenterror', event => {
      playbackError = String(event.detail)
    })
    video.startTorrent()
    await waitFor(() => video.currentTime > 0.4 && video.wasmAudio, 'initial playback')
    check(video.wasmAudio.length === 2 && video.wasmSubs.length === 1, 'Missing tracks')
    if (!video.wasmAudio[0].enabled) video.wasmAudio[0].enabled = true
    await waitFor(() => video.currentTime > 1.3 && !video.seeking && video.wasmAudio[0].enabled, 'AC3 audio')
    video.wasmSubs[0].mode = 'showing'
    video.currentTime = 45
    await waitFor(() => video.currentTime > 45.2 && !video.seeking, 'seek to 45 seconds')
    await waitFor(() => video.textTracks[0]?.activeCues?.length, 'active subtitle')
    check(video.textTracks[0].activeCues[0].text.includes('Проверка перемотки'), 'Wrong subtitle')
    video.wasmAudio[1].enabled = true
    await waitFor(
      () => video.currentTime > 46.5 && video.readyState >= 3 && !video.seeking && video.wasmAudio[1].enabled,
      'AAC audio',
    )
    return video
  }

  const root = await fetch(Torserver.url() + '/', { headers })
  check(root.ok, 'Server URL is unavailable')
  const settings = await call('connected')
  check(settings.CacheSize > 0 && Torserver.gstWork() === (mode === 'hls'), 'Server capability check failed')
  if (shared) {
    const response = await fetch(Torserver.url() + '/settings', {
      method: 'POST',
      headers,
      body: JSON.stringify({ action: 'set', sets: { TrackTimecode: true } }),
    })
    check(response.status === 403, 'HTTP player changed server settings')
  } else {
    await call('saveSettings', { ...settings, TrackTimecode: true })
  }
  const { hash, saved } = await call('hash', {
    link: magnet,
    title: 'Тест PRISMA',
    poster: null,
    data: { movie: { title: 'Тест' } },
  })
  check(saved === false, 'Temporary torrent was saved')
  let file
  await bounded(
    (async () => {
      do {
        await new Promise(resolve => setTimeout(resolve, 200))
        file = (await call('files', hash)).file_stats?.[0]
      } while (!file)
    })(),
    'metadata',
  )
  const url = Torserver.stream(file.path, hash, file.id)
  if (shared) {
    // Android converts a GStreamer URL into a direct link before passing
    // it to PMA or ViMu. The new player does not know the web credentials.
    const direct = Torserver.toPlayUrl(Torserver.externalUrl(url))
    await window.probePlayerStream(direct)
    for (const start of [1024, 0, 4096, 65536, 2048, 131072]) {
      const range = 'bytes=' + start + '-' + (start + 1023)
      const response = await fetch(direct, { headers: { Range: range } })
      check(response.status === 206, 'Native player rejected: ' + response.status)
      check((await response.arrayBuffer()).byteLength === 1024, 'Incomplete native range')
    }
  }
  let ends
  let hls
  let multiAudio = false
  let video = document.createElement('video')
  video.muted = true
  document.body.append(video)

  function attachHls(source, startPosition = 0) {
    const player = new Hls({ enableWorker: false, maxBufferLength: 8, maxMaxBufferLength: 8, startPosition })
    player.on(Hls.Events.ERROR, (name, error) => {
      if (error.fatal) playbackError = error.details
    })
    player.loadSource(source)
    player.attachMedia(video)
    return player
  }

  if (mode === 'hls') {
    check(url.includes('master.m3u8'), 'Missing HLS master URL')
    const probe = await call('probe', hash, file.id)
    check(probe.Tracks[0].Type === 'video' && probe.Tracks[1].Type === 'audio', 'Unexpected probe')
    multiAudio = file.path.endsWith('.mkv')
    if (multiAudio) {
      const audio = probe.Tracks.filter(track => track.Type === 'audio')
      check(audio.length === (uhd ? 9 : 2), 'Unexpected number of HLS audio tracks')
      if (uhd) {
        const track = probe.Tracks[0]
        check(track.Codec === 'hevc' && track.BitDepth === 10 && track.VideoTransfer === 'pq', 'Missing HEVC HDR10')
        check(audio[0].Codec === 'ac3' && audio[1].Codec === 'eac3', 'Unexpected audio formats')
      }
      check(
        probe.Tracks.some(track => track.Type === 'subtitle'),
        'Missing embedded HLS subtitles',
      )
    }
    hls = attachHls(url)
  } else {
    const direct = await openDirect(url, file)
    ends = direct.ends
    if (mode === 'wasm') video = await checkWasm(direct.stream)
    else video.src = direct.stream
  }
  if (mode !== 'wasm') {
    await bounded(video.play(), 'video playback')
    video.currentTime = 16
    await waitFor(() => video.currentTime > 16.25 && !video.seeking, 'seek to 16 seconds')
  }
  if (multiAudio) {
    // PRISMA restarts the stream at the position of the outgoing player.
    video.currentTime = 45
    await waitFor(() => video.currentTime >= 45.25 && !video.seeking, 'seek before changing HLS audio')
    const position = video.currentTime
    video.pause()
    hls.destroy()
    video.remove()

    video = document.createElement('video')
    video.muted = true
    document.body.append(video)
    const second = Torserver.streamAudio(url, 1)
    check(second === Torserver.stream(file.path, hash, file.id, 1), 'Wrong HLS audio URL')
    hls = attachHls(second, position)
    await waitFor(() => hls.subtitleTracks.length === 1, 'HLS subtitle playlist')
    hls.subtitleTrack = 0

    // WebKit can resolve play() during the initial MSE seek, then leave
    // the clock stopped. Check both the restored frame and actual progress.
    await waitFor(
      () =>
        video.readyState >= HTMLMediaElement.HAVE_CURRENT_DATA &&
        !video.seeking &&
        Math.abs(video.currentTime - position) < 0.25,
      'restored HLS position',
    )
    await bounded(video.play(), 'HLS playback after an audio switch')
    await waitFor(() => video.currentTime >= position + 0.25 && !video.seeking, 'second HLS audio track')
    await waitFor(
      () =>
        Array.from(video.textTracks).some(track =>
          Array.from(track.activeCues || []).some(cue => cue.text.includes('Проверка перемотки')),
        ),
      'synchronized HLS subtitle',
    )
  }
  video.pause()
  const [width, height] = uhd ? [3840, 2160] : [1280, 720]
  check(video.videoWidth === width && video.videoHeight === height, 'Unexpected frame size')
  const time = video.currentTime
  await call('viewedSet', hash, 1, time)
  const viewed = await call('viewed', hash)
  check(Math.abs(viewed[0].timecode - time) < 0.001, 'Playback position did not round-trip')
  if (mode === 'wasm') video.destroy()
  if (hls) hls.destroy()
  await call('drop', hash)
  return { time, ends }
}
