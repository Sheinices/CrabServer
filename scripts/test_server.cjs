// Start a disposable server, using only a temporary data directory and a loopback port.
'use strict'

const assert = require('node:assert/strict')
const { spawn } = require('node:child_process')
const { once } = require('node:events')
const { mkdtempSync, rmSync } = require('node:fs')
const { tmpdir } = require('node:os')
const { join, resolve } = require('node:path')
const { setTimeout: delay } = require('node:timers/promises')

async function withServer(args, test, options = {}) {
  const directory = mkdtempSync(join(tmpdir(), 'crabserver-test-'))
  const binary = process.env.CRAB_TEST_BIN || resolve(__dirname, '../target/debug/crabserver')
  const env = Object.fromEntries(Object.entries(process.env).filter(([name]) => !name.startsWith('CRAB_')))
  try {
    options.prepare?.(directory)
  } catch (error) {
    rmSync(directory, { recursive: true, force: true })
    throw error
  }
  const child = spawn(binary, ['--ip', '127.0.0.1', '--path', directory, '--port', '0', ...args], {
    env: { ...env, RUST_LOG: 'crabserver=info', ...options.env },
    stdio: ['ignore', 'pipe', 'pipe'],
  })
  let log = ''
  let failed
  child.on('error', error => { failed = error })
  const capture = data => { log += data }
  child.stdout.on('data', capture)
  child.stderr.on('data', capture)
  try {
    const base = /http:\/\/127\.0\.0\.1:\d+/
    for (let i = 0; !base.test(log) && i < 200 && child.exitCode === null; i++) {
      if (failed) throw failed
      await delay(50)
    }
    assert.match(log, base)
    const address = log.match(base)[0]
    const request = async (path, body) => {
      const response = await fetch(address + path, {
        method: body === undefined ? 'GET' : 'POST',
        // Node sends Sec-Fetch-Mode without the browser's same-origin context.
        headers: body === undefined ? {} : { Origin: address, 'Content-Type': 'application/json' },
        body: body === undefined ? undefined : JSON.stringify(body),
        signal: AbortSignal.timeout(20000),
      })
      const data = await response.text()
      if (!response.ok) throw new Error(path + ' ' + response.status + ' ' + data)
      return data ? JSON.parse(data) : null
    }
    return await test({ directory, address, request, child, log: () => log })
  } finally {
    if (!failed && child.exitCode === null && child.signalCode === null) {
      const exit = once(child, 'exit')
      child.kill('SIGTERM')
      await exit
    }
    rmSync(directory, { recursive: true, force: true })
  }
}

module.exports = { withServer }
