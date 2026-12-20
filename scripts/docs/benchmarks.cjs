// Generate Markdown figures and the corresponding inline SVG for the offline guide.
'use strict'

const assert = require('node:assert/strict')

// These versions describe the measurements, independent of the current build.
const release = '0.3.5'
const servers = ['CrabServer', 'TorrServer']
const pieces = [256, 2048]
const rounds = 10
const streaming = [
  { key: 'mib_per_second', label: 'Скорость потока, МиБ/с', unit: 'rate' },
  { key: 'first_byte_ms', label: 'До первого байта, мс', unit: 'ms' },
  { key: 'peak_mib', label: 'Пик памяти (RSS), МиБ', unit: 'memory' },
]
const seeking = [
  { key: 'first_byte_ms', label: 'Начало файла, мс', unit: 'ms' },
  { key: 'forward_ms', label: 'Переход к 192 МиБ, мс', unit: 'ms' },
  { key: 'backward_ms', label: 'Возврат к 96 МиБ, мс', unit: 'ms' },
]

function readRun(read, mode, size, metrics) {
  const suffix = mode === 'responsive' ? '' : mode + '-'
  const name = `docs/benchmarks/release-${release}-${suffix}${size}.jsonl`
  const [info, seed, ...rows] = read(name).trim().split('\n').map(line => JSON.parse(line))
  assert.equal(seed.piece_bytes, size * 1024, name)
  assert.equal(info.common.ResponsiveMode, mode === 'responsive', name)
  const mib = 1024 * 1024
  assert.equal(info.common.CacheSize, 64 * mib, name)
  if (mode === 'seek') {
    assert.deepEqual(info.seek, {
      offsets: { first_byte_ms: 0, forward_ms: 192 * mib, backward_ms: 96 * mib },
      length: 8 * mib,
    }, name)
  } else {
    assert.equal(info.seek, undefined, name)
  }
  const summaries = rows.splice(-servers.length)
  assert.equal(rows.length, rounds * servers.length, name)

  return servers.map(server => {
    const samples = rows.filter(row => row.server === server)
    const median = summaries.find(row => row.server === server)?.median
    assert.ok(median, `${name}: no summary for ${server}`)
    assert.equal(samples.length, rounds, name)
    assert.ok(samples.every((row, i) => row.round === i + 1), name)
    for (const { key } of metrics) {
      const values = samples.map(row => row[key]).sort((a, b) => a - b)
      assert.ok(values.every(value => Number.isFinite(value) && value > 0), `${name}: ${key}`)
      const lower = Math.floor((values.length - 1) / 2)
      const upper = Math.floor(values.length / 2)
      const expected = (values[lower] + values[upper]) / 2
      assert.equal(median[key], expected, `${name}: ${server} ${key}`)
    }
    return median
  })
}

function plot({ runs, metrics }, maxima) {
  const rows = metrics.map(({ key, label, unit }, index) => {
    const digits = unit === 'rate' ? 0 : 1
    const hint = unit === 'rate' ? 'чем выше, тем лучше' : 'чем ниже, тем лучше'
    const format = new Intl.NumberFormat('ru-RU', {
      minimumFractionDigits: digits,
      maximumFractionDigits: digits,
      useGrouping: false,
    })
    const series = servers.map((server, row) => {
      const bars = runs.map((pair, column) => {
        const value = pair[row][key]
        const width = (104 * value / maxima[unit]).toFixed(2)
        // The script records hundredths. A median can add one more decimal place.
        const number = format.format(Number(value.toFixed(3)))
        return `      <g transform="translate(${142 + 187 * column} 0)">
        <rect class="${server}" width="${width}" height="14" rx="2"/>
        <text class="value" x="173" y="14">${number}</text>
      </g>`
      })
      return `    <g transform="translate(0 ${36 + 27 * row})">
      <text x="15" y="14">${server}</text>
${bars.join('\n')}
    </g>`
    })
    return `  <g transform="translate(0 ${49 + 104 * index})">
    <text class="label" x="15" y="18">${label}</text>
    <text class="hint" x="502" y="18">${hint}</text>
${series.join('\n')}
  </g>`
  })

  return `  <rect class="surface" width="520" height="352" rx="12"/>
  <g class="label">
    <text x="15" y="28">Размер части</text>
    <text x="228" y="28" text-anchor="middle">256 КиБ</text>
    <text x="415" y="28" text-anchor="middle">2 МиБ</text>
  </g>
  <path class="rule" d="M15 42H505 M15 137H505 M15 241H505"/>
${rows.join('\n')}`
}

function svg(body, title, css = '') {
  const style = css ? `  <style>\n${css}  </style>\n` : ''
  return `<svg xmlns="http://www.w3.org/2000/svg" class="benchmark" width="585" height="396" viewBox="0 0 520 352" role="img">
  <title>${title}</title>
${style}${body}
</svg>
`
}

function benchmarkCharts(read) {
  const charts = [
    { mode: 'verified', title: 'С проверкой частей', metrics: streaming },
    { mode: 'responsive', title: 'Быстрое чтение', metrics: streaming },
    { mode: 'seek', title: 'Первый байт после перемотки', metrics: seeking },
  ]
  // Start at zero and share the scale for each unit across all figures.
  const maxima = {}
  for (const chart of charts) {
    chart.runs = pieces.map(size => readRun(read, chart.mode, size, chart.metrics))
    for (const { key, unit } of chart.metrics) {
      const values = chart.runs.flat().map(sample => sample[key])
      maxima[unit] = Math.max(maxima[unit] || 0, ...values)
    }
  }

  const css = read('scripts/docs/benchmarks.css')
  const files = {}
  const inline = new Map()
  for (const chart of charts) {
    const file = `docs/benchmarks/${chart.mode}.svg`
    const body = plot(chart, maxima)
    const title = `CrabServer ${release} и TorrServer MatriX.152. ${chart.title}. Медианы ${rounds} пар запусков.`
    files[file] = svg(body, title, css)
    inline.set(file, description => svg(body, description))
  }
  return { css, files, inline }
}

module.exports = { benchmarkCharts }
