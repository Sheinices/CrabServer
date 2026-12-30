// Load the real adapter from a local PRISMA checkout. Keep client assets
// out of CrabServer's executable and source distribution.
const { readFileSync } = require('node:fs')
const { join } = require('node:path')

function clientSource(root, server, auth) {
  const read = path => readFileSync(join(root, path), 'utf8')

  function expose(path, name) {
    const text = read('src/' + path + '.js')
      .replace(/^import .*$/gm, '')
      .replace(/export default /g, 'return ')
    return 'const ' + name + '=(()=>{' + text + '\n})();\n'
  }

  function take(path, name) {
    const text = read('src/' + path + '.js')
    const start = text.indexOf('function ' + name + '(')
    const end = text.indexOf('\n}', start)
    if (start < 0 || end < 0) throw new Error('Missing PRISMA function ' + name)
    return text.slice(start, end + 2)
  }

  function adapter() {
    // PRISMA ships a transpiled adapter. Use the same build the TV loads.
    const app = read('dest/app.js')
    const start = app.lastIndexOf('var network', app.indexOf('var gst_check'))
    const definition = app.indexOf('var Torserver = {', start)
    const end = app.indexOf('\n  };', definition)
    if (start < 0 || definition < 0 || end < 0) throw new Error('Incompatible PRISMA adapter in dest/app.js')
    return 'const Utils$1 = Utils;\n' + app.slice(start, end + 6)
  }

  // Isolate only UI callbacks, session headers, and device preferences.
  // The request code, preloader, MSE worker, and WASM binary are original.
  const preferences = {
    torrserver_url: server,
    torrserver_login: 'player',
    torrserver_password: auth || '',
  }
  const enabled = ['torrserver_preload', 'torrserver_gts', 'torrserver_wasm', 'torrserver_wasm_parallel']
  if (auth) enabled.push('torrserver_auth')

  return [
    '(() => {',
    expose('utils/arrays', 'Arrays'),
    expose('utils/subscribe', 'Subscribe'),
    expose('utils/base64', 'Base64'),
    // The test uses device-wide player settings and no account profiles.
    'const storageKey = name => name;',
    take('core/storage/storage', 'get'),
    take('utils/utils', 'checkEmptyUrl'),
    'const readed = ' + JSON.stringify(preferences) + ', reserve = {}, early = {}, loaded = true;',
    'const enabled = ' + JSON.stringify(enabled) + ';',
    'const Storage = {get, value: key => readed[key], field: key => enabled.includes(key)};',
    'const Platform = {is: name => name === "android", chromeVersion: () => 145};',
    'const Prisma = {Listener: Subscribe()}, Noty = {show: console.error}, Lang = {translate: s => s};',
    'const Mirrors = {connected: () => true, matchUrl: () => false};',
    'const ClientSession = {hold(){}, headers: () => ({}), ours: () => false}, Manifest = {};',
    'const Loading = {start(){}, buffer(){}, stop(){}};',
    'const Utils = {checkEmptyUrl, clearCard: x => x, bytesToSize: String};',
    expose('utils/reguest', 'Request'),
    adapter(),
    expose('interaction/player/video/torrent_fetch', 'fetchTorrent'),
    take('interaction/torrent', 'preload'),
    take('interaction/player/info', 'bufferPercent'),
    read('src/interaction/player/track_info.js').split('export {')[0],
    expose('interaction/player/video/torrent_wasm', 'TorrentWasm'),
    'window.client = {Torserver, fetchTorrent, preload, bufferPercent, TorrentWasm};',
    '})();',
  ].join('\n')
}

module.exports = clientSource
