// Render the public Markdown guides as a single offline file. See docs/rust.md.
'use strict'

const { createHash } = require('node:crypto')
const fs = require('node:fs')
const path = require('node:path')
const { pathToFileURL } = require('node:url')
const { benchmarkCharts } = require('./benchmarks.cjs')

const root = path.resolve(__dirname, '../..')
const output = path.join(root, 'dist', 'CrabServer-Guide.html')
const read = file => fs.readFileSync(path.resolve(root, file), 'utf8').replace(/\r\n?/g, '\n')
const tool = name => require.resolve(name, { paths: [path.join(root, 'target/docs-tools'), __dirname] })

const groups = {
  'Начало работы': {
    guide: 'Обзор',
    comparison: 'Сравнение с TorrServer',
    usage: 'Первый просмотр',
    troubleshooting: 'Решение проблем',
  },
  'Установка': {
    install: 'Команды установки',
    crabplay: 'CrabPlay для Android',
    windows: 'Windows',
    macos: 'macOS',
    linux: 'Linux и systemd',
    docker: 'Docker Compose',
  },
  'Управление сервером': {
    settings: 'Настройки и кэш',
    gstreamer: 'Видео и GStreamer',
    access: 'Сеть и HTTPS',
    waf: 'Защита WAF',
    telegram: 'Telegram',
    administration: 'Данные и обновление',
  },
  'Разработка': {
    mobile: 'Сервер в приложении',
    apple: 'iOS и Apple TV',
    android: 'Android и Kotlin',
    rust: 'Сборка и Rust',
    api: 'HTTP API',
    memory: 'Потребление памяти',
  },
  'О проекте': {
    project: 'CrabServer',
    license: 'Лицензия',
  },
}

const files = { guide: 'docs/README.md', project: 'README.md', license: 'LICENSE' }
const pages = Object.entries(groups).flatMap(([group, entries]) =>
  Object.entries(entries).map(([id, title]) => ({
    id, group, title, source: files[id] || `docs/${id}.md`,
  })),
)

function projectMarkdown(source, title) {
  // The guide already embeds the logo. Turn collapsible sections into
  // searchable headings while keeping raw HTML disabled in the reader.
  return source
    .replace(/^<!-- github-header -->\n[\s\S]*?\n<!-- \/github-header -->/, `# ${title}`)
    .replace(/^<details>\n<summary>([^<\n]+)<\/summary>$/gm, '### $1')
    .replace(/^<\/details>$/gm, '')
}

function renderPage(page, md, Slugger, ids, links, charts) {
  const slugger = new Slugger()
  const source = read(page.source)
  if (page.id === 'license') {
    return `<h1>GNU GPL v3</h1><pre class="license">${md.utils.escapeHtml(source)}</pre>`
  }
  const markdown = page.id === 'project' ? projectMarkdown(source, page.title) : source
  const tokens = md.parse(markdown, {})
  for (const [i, token] of tokens.entries()) {
    // Markdown table alignment is emitted as inline CSS by default. Keep it
    // in the reader stylesheet so the page needs no inline style permission.
    if (token.type === 'th_open' || token.type === 'td_open') {
      const align = /^text-align:(left|center|right)$/.exec(token.attrGet('style'))
      if (align) token.attrs[token.attrIndex('style')] = ['class', 'align-' + align[1]]
    }
    if (token.type === 'heading_open') {
      const title = tokens[i + 1].children.map(child => child.content).join('')
      const id = page.id + '--' + slugger.slug(title)
      token.attrSet('id', id)
      ids.add(id)
    }
    if (token.type === 'paragraph_open' && tokens[i + 1]?.content.startsWith('[Все руководства]')) {
      token.attrSet('class', 'shortcuts')
    }
    for (const child of token.children || []) {
      if (child.type === 'image') {
        // Only embed charts generated from local benchmark records. The reader's
        // stylesheet controls their theme, including manual switches in WebKit.
        const src = child.attrGet('src')
        const file = path.posix.join(path.posix.dirname(page.source), src)
        const render = charts.inline.get(file)
        if (!render) throw new Error(`${page.source} uses an unknown image: ${src}`)
        child.type = 'html_inline'
        child.content = render(md.utils.escapeHtml(child.content))
        continue
      }
      if (child.type !== 'link_open') continue
      const href = child.attrGet('href')
      if (/^https?:\/\//.test(href)) {
        child.attrSet('target', '_blank')
        child.attrSet('rel', 'noopener noreferrer')
        continue
      }
      const [file, fragment] = decodeURI(href).split('#')
      const target = file ? path.posix.join(path.posix.dirname(page.source), file) : page.source
      const destination = pages.find(other => other.source === target)
      if (!destination) throw new Error(`${page.source} links to unknown page ${href}`)
      const id = destination.id + (fragment ? '--' + fragment : '')
      links.push({ source: page.source, id })
      child.attrSet('href', '#' + id)
    }
  }
  return md.renderer.render(tokens, md.options, {})
}

// The standalone reader has one inline stylesheet and one script. Permit only
// their exact contents on the server, including the template's whitespace.
function contentPolicy(html) {
  function hash(tag) {
    const blocks = html.split('<' + tag + '>')
    if (blocks.length !== 2) throw new Error('Expected exactly one ' + tag + ' in the reader')
    const body = blocks[1].split('</' + tag + '>')[0]
    return "'sha256-" + createHash('sha256').update(body).digest('base64') + "'"
  }

  return [
    "default-src 'none'",
    'script-src ' + hash('script'),
    'style-src ' + hash('style'),
    'img-src data:',
    "base-uri 'none'",
    "frame-ancestors 'none'",
    "form-action 'none'",
  ].join('; ') + '\n'
}

function updateReader(html, charts) {
  const files = {
    ...charts.files,
    'web/guide.html': html,
    'web/guide.csp': contentPolicy(html),
  }
  const check = process.argv.includes('--check')
  for (const [file, contents] of Object.entries(files)) {
    const dest = path.join(root, file)
    if (fs.existsSync(dest) && read(file) === contents) continue
    if (check) throw new Error(file + ' is stale. Run node scripts/docs/build.cjs')
    fs.writeFileSync(dest, contents)
  }
  if (!check) {
    fs.mkdirSync(path.dirname(output), { recursive: true })
    fs.writeFileSync(output, html)
  }
}

async function build() {
  const MarkdownIt = require(tool('markdown-it'))
  const { default: Slugger } = await import(pathToFileURL(tool('github-slugger')))
  const md = new MarkdownIt({ html: false })
  const charts = benchmarkCharts(read)
  const version = read('Cargo.toml').match(/^version = "([^"]+)"/m)[1]
  const ids = new Set(pages.map(page => page.id))
  const links = []

  for (const file of fs.readdirSync(path.join(root, 'docs'))) {
    if (file.endsWith('.md') && !pages.some(page => page.source === 'docs/' + file)) {
      throw new Error('Add ' + file + ' to the guide navigation')
    }
  }

  const nav = Object.entries(groups).map(([group, entries]) => {
    const items = Object.entries(entries).map(([id, title]) =>
      `<a href="#${id}">${title}</a>`,
    )
    return `<section><h2>${group}</h2>${items.join('\n')}</section>`
  }).join('\n')
  const articles = pages.map(page => {
    const content = renderPage(page, md, Slugger, ids, links, charts)
    return `<article id="${page.id}" data-group="${page.group}" tabindex="-1">\n${content}</article>`
  }).join('\n')
  for (const { source, id } of links) {
    if (!ids.has(id)) throw new Error(`Broken reference in ${source}: #${id}`)
  }

  const parts = {
    articles,
    nav,
    version,
    logo: fs.readFileSync(path.join(root, 'web/logo.png')).toString('base64'),
    css: read('scripts/docs/reader.css') + '\n' + charts.css,
    js: read('scripts/docs/reader.js'),
  }
  const html = read('scripts/docs/page.html').replace(/\{\{(\w+)\}\}/g, (_, key) => {
    if (!Object.hasOwn(parts, key)) throw new Error('Unknown template field ' + key)
    return parts[key]
  })
  updateReader(html, charts)
  console.log(`${pages.length} pages, ${links.length} links, web/guide.html verified`)
}

build().catch(error => {
  console.error(error.message)
  process.exitCode = 1
})
