// An isolated Chromium seeder and a local HTTPS WebTorrent tracker.
// Requires Playwright, ws and OpenSSL. Does not use any public torrent.
'use strict'

const assert = require('node:assert/strict')
const { createHash } = require('node:crypto')
const { execFileSync, spawn } = require('node:child_process')
const { once } = require('node:events')
const { mkdtempSync, readFileSync, rmSync } = require('node:fs')
const { createServer } = require('node:https')
const { tmpdir } = require('node:os')
const { join, resolve } = require('node:path')
const { setTimeout: delay } = require('node:timers/promises')
const { chromium } = require('playwright')
const { WebSocketServer } = require('ws')

const piece = 65536
const size = 4 * piece + 531
const expected = Buffer.from(Array.from({ length: size }, (_, i) => i % 251))
const peer = '-CR0001-123456789012'
const digest = value => createHash('sha1').update(value).digest()

function torrent(url) {
  const sums = []
  for (let i = 0; i < size; i += piece) {
    sums.push(digest(expected.subarray(i, i + piece)))
  }
  const metadata = Buffer.concat([
    Buffer.from('d6:lengthi' + size + 'e4:name8:test.mp412:piece lengthi' + piece + 'e'),
    Buffer.from('6:pieces' + sums.length * 20 + ':'),
    ...sums,
    Buffer.from('e'),
  ])
  return {
    hash: digest(metadata),
    file: Buffer.concat([
      Buffer.from('d8:announce' + url.length + ':' + url + '4:info'),
      metadata,
      Buffer.from('e'),
    ]),
  }
}

async function seed({ offer, peerId, infoHash, bytes, block }) {
  const pc = new RTCPeerConnection({ iceServers: [] })
  window.connection = pc
  pc.ondatachannel = ({ channel }) => {
    channel.binaryType = 'arraybuffer'
    const send = view => channel.send(view.buffer)
    let handshake = true
    let received = new Uint8Array(0)
    channel.onmessage = event => {
      const chunk = new Uint8Array(event.data)
      const buffer = new Uint8Array(received.length + chunk.length)
      buffer.set(received)
      buffer.set(chunk, received.length)
      received = buffer

      if (handshake) {
        if (received.length < 68) return
        const msg = received.slice(0, 68)
        received = received.slice(68)
        if (!infoHash.every((b, i) => b === msg[i + 28])) {
          throw new Error('BitTorrent hash mismatch')
        }
        msg.fill(0, 20, 28)
        msg.set(new TextEncoder().encode(peerId), 48)
        send(msg)
        send(new Uint8Array([0, 0, 0, 2, 5, 0xf8])) // Five available pieces
        send(new Uint8Array([0, 0, 0, 1, 1])) // Unchoke
        handshake = false
      }

      while (received.length >= 4) {
        const input = new DataView(received.buffer)
        const length = input.getUint32(0)
        if (received.length < length + 4) break
        received = received.slice(length + 4)
        if (length !== 13 || input.getUint8(4) !== 6) continue
        const index = input.getUint32(5)
        const begin = input.getUint32(9)
        const count = input.getUint32(13)
        const offset = index * block + begin
        if (count > 16384 || offset + count > bytes) throw new Error('Invalid piece request')
        const response = new Uint8Array(13 + count)
        const header = new DataView(response.buffer)
        header.setUint32(0, 9 + count)
        header.setUint8(4, 7)
        header.setUint32(5, index)
        header.setUint32(9, begin)
        for (let n = 0; n < count; n++) response[13 + n] = (offset + n) % 251
        // Keep the connection alive until the server has sampled it. A
        // complete torrent may release its seed immediately after the last block.
        if (offset + count === bytes) {
          window.finish = () => send(response)
        } else {
          send(response)
        }
      }
    }
  }

  await pc.setRemoteDescription(offer)
  await pc.setLocalDescription(await pc.createAnswer())
  if (pc.iceGatheringState !== 'complete') {
    await new Promise(resolve => {
      pc.onicegatheringstatechange = () => {
        if (pc.iceGatheringState === 'complete') resolve()
      }
    })
  }
  // Keep the local tracker test on loopback even when Chromium advertises
  // a VPN or a bridge. ICE can still learn the loopback peer from checks.
  const answer = pc.localDescription.toJSON()
  answer.sdp = answer.sdp.split('\r\n')
    .filter(line => !line.startsWith('a=candidate:') || line.includes(' 127.0.0.1 '))
    .join('\r\n')
  return answer
}

async function run(directory) {
  const cert = join(directory, 'cert.pem')
  const key = join(directory, 'key.pem')
  execFileSync('openssl', [
    'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1', '-subj', '/CN=localhost',
    '-addext', 'subjectAltName=IP:127.0.0.1', '-addext', 'basicConstraints=critical,CA:FALSE',
    '-out', cert, '-keyout', key,
  ], { stdio: 'ignore' })

  const https = createServer({ cert: readFileSync(cert), key: readFileSync(key) })
  const wss = new WebSocketServer({ server: https, maxPayload: 65536 })
  https.listen(0, '127.0.0.1')
  await once(https, 'listening')
  const url = 'wss://127.0.0.1:' + https.address().port + '/announce'
  const { file, hash } = torrent(url)
  const binary = process.env.CRAB_TEST_BIN || resolve(__dirname, '../target/debug/crabserver')
  const args = ['--ip', '127.0.0.1', '--path', directory, '--port', '0', '--allow-local-sources']
  const child = spawn(binary, args, {
    env: { ...process.env, SSL_CERT_FILE: cert, RUST_LOG: 'crabserver=info' },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let log = ''
  const capture = data => { log += data }
  child.stdout.on('data', capture)
  child.stderr.on('data', capture)
  let browser
  try {
    browser = await chromium.launch({
      args: ['--disable-features=WebRtcHideLocalIpsWithMdns', '--allow-loopback-in-peer-connection'],
    })
    const page = await browser.newPage()
    const answered = new Promise((resolve, reject) => {
      page.on('pageerror', reject)
      wss.once('connection', socket => {
        socket.once('message', async data => {
          try {
            const message = JSON.parse(data)
            assert.equal(message.info_hash, hash.toString('latin1'))
            const { offer, offer_id } = message.offers[0]
            const answer = await page.evaluate(seed, {
              offer, peerId: peer, infoHash: [...hash], bytes: size, block: piece,
            })
            socket.send(JSON.stringify({
              action: 'announce',
              info_hash: message.info_hash,
              peer_id: peer,
              offer_id,
              answer,
            }))
            resolve()
          } catch (error) {
            reject(error)
          }
        })
      })
    })

    const base = /http:\/\/127\.0\.0\.1:\d+/
    for (let i = 0; !base.test(log) && i < 80 && child.exitCode === null; i++) {
      await delay(50)
    }
    assert.match(log, base)
    const address = log.match(base)[0]
    const request = async (path, body) => {
      // Identify local panel requests and let fetch set the multipart boundary.
      const headers = {}
      let payload = body
      if (body !== undefined) {
        headers.Origin = address
        if (!(body instanceof FormData)) {
          headers['Content-Type'] = 'application/json'
          payload = JSON.stringify(body)
        }
      }

      const response = await fetch(address + path, {
        method: body === undefined ? 'GET' : 'POST',
        headers,
        body: payload,
        signal: AbortSignal.timeout(20000),
      })
      if (!response.ok) throw new Error(path + ' ' + response.status + ' ' + await response.text())
      return response
    }
    await request('/settings', {
      action: 'set',
      sets: {
        DisableDHT: true,
        DisablePEX: true,
        RetrackersMode: 0,
        EnableWebTorrent: true,
        WebTorrentSTUN: '',
        TorrentDisconnectTimeout: 15,
      },
    })
    const form = new FormData()
    form.append('file', new Blob([file]), 'local.torrent')
    const hex = hash.toString('hex')
    const playback = async () => {
      const item = await (await request('/torrent/upload', form)).json()
      assert.equal(item.hash, hex)
      const stream = await request('/stream/test.mp4?link=' + hex + '&index=1&play')
      const data = Buffer.from(await stream.arrayBuffer())
      assert.equal(data.length, size)
      assert(expected.equals(data))
    }
    const inspect = async () => {
      await answered
      await page.waitForFunction(() => window.finish !== undefined, null, { timeout: 14000 })
      const stats = await (await request('/cache', { action: 'stats', hash: hex, peers: true })).json()
      assert.equal(stats.peers.length, 1)
      assert.equal(stats.peers[0].transport, 'WebRTC')
      await page.evaluate(() => window.finish())
    }
    await Promise.all([playback(), inspect()])
    console.log('OK Chromium → WebRTC → CrabServer, local WSS tracker,', size, 'verified bytes')
  } catch (error) {
    console.error(log.slice(-1600))
    throw error
  } finally {
    if (browser) await browser.close()
    for (const ws of wss.clients) ws.terminate()
    wss.close()
    https.close()
    if (child.exitCode === null && child.signalCode === null) {
      const exit = once(child, 'exit')
      child.kill('SIGTERM')
      await exit
    }
  }
}

const directory = mkdtempSync(join(tmpdir(), 'crabserver-rtc-'))
run(directory).catch(error => {
  console.error(error)
  process.exitCode = 1
}).finally(() => rmSync(directory, { recursive: true, force: true }))
