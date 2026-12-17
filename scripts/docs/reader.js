'use strict'

const root = document.documentElement
const byId = id => document.getElementById(id)
const articles = [...document.querySelectorAll('main article')]
const chapters = byId('chapters')
const outline = byId('outline')
const query = byId('query')
const results = byId('results')
const compact = matchMedia('(max-width: 55rem)')
const theme = byId('theme')
let current
let sections = []
let menuScroll = 0

function setTheme(value) {
  root.dataset.theme = value
  const label = value === 'dark' ? 'Включить светлую тему' : 'Включить тёмную тему'
  theme.title = label
  theme.setAttribute('aria-label', label)
}

function initialTheme() {
  try {
    const saved = localStorage.getItem('crab-guide-theme')
    if (saved === 'light' || saved === 'dark') return saved
  } catch {
    // Local file storage can be disabled.
  }
  return matchMedia('(prefers-color-scheme: dark)').matches ? 'dark' : 'light'
}

function setMenu(open) {
  if (open && !root.classList.contains('menu-open')) menuScroll = scrollY
  root.classList.toggle('menu-open', open)
  byId('menu').setAttribute('aria-expanded', String(open))
  byId('sidebar').setAttribute('role', open ? 'main' : 'complementary')
  byId('menu-title').hidden = !open
  if (compact.matches) scrollTo(0, open ? 0 : menuScroll)
}

function focusSearch() {
  if (compact.matches) setMenu(true)
  byId('sidebar').scrollTop = 0
  query.focus()
  query.select()
}

function makeLink(id, label, caption) {
  const link = document.createElement('a')
  link.href = '#' + id
  if (caption) {
    const meta = document.createElement('small')
    meta.textContent = caption
    link.append(meta)
  }
  link.append(label)
  return link
}

function chapterLink(article) {
  return chapters.querySelector('a[href="#' + article.id + '"]')
}

function showNeighbours(article) {
  const index = articles.indexOf(article)
  const nav = byId('neighbours')
  nav.replaceChildren()
  for (const direction of [-1, 1]) {
    const page = articles[index + direction]
    if (!page) continue
    const caption = direction < 0 ? 'Назад' : 'Далее'
    const link = makeLink(page.id, chapterLink(page).textContent, caption)
    if (direction > 0) link.className = 'next'
    nav.append(link)
  }
  nav.hidden = false
}

function markSection() {
  if (outline.hidden || !outline.offsetWidth || !sections.length) return
  const threshold = document.querySelector('header').offsetHeight + 60
  let active = sections[0]
  for (const section of sections) {
    if (section.heading.getBoundingClientRect().top > threshold) break
    active = section
  }
  if (scrollY + innerHeight >= root.scrollHeight - 2) active = sections.at(-1)
  if (active.link.hasAttribute('aria-current')) return
  outline.querySelector('[aria-current]')?.removeAttribute('aria-current')
  active.link.setAttribute('aria-current', 'location')
  const box = active.link.getBoundingClientRect()
  if (box.top < threshold || box.bottom > innerHeight) {
    outline.scrollTop = active.link.offsetTop - outline.clientHeight / 2
  }
}

function showOutline(article) {
  sections = [...article.querySelectorAll('h2, h3')].map(heading => {
    const link = makeLink(heading.id, heading.textContent)
    if (heading.tagName === 'H3') link.className = 'sub'
    return { heading, link }
  })
  outline.hidden = sections.length < 2
  outline.querySelector('nav').replaceChildren(...sections.map(section => section.link))
  outline.scrollTop = 0
}

function route() {
  let target
  try {
    target = byId(decodeURIComponent(location.hash.slice(1)))
  } catch {
    target = null
  }
  if (target === byId('content')) target = current || articles[0]
  const article = target?.closest('article') || articles[0]
  if (root.classList.contains('menu-open')) setMenu(false)
  if (query.value) {
    query.value = ''
    search()
  }
  if (current !== article) {
    current = article
    for (const page of articles) page.hidden = page !== article
    const active = chapterLink(article)
    chapters.querySelector('[aria-current]')?.removeAttribute('aria-current')
    active.setAttribute('aria-current', 'page')
    byId('trail').textContent = 'Документация  /  ' + article.dataset.group
    document.title = article.querySelector('h1').textContent + ' · CrabServer'
    showNeighbours(article)
    showOutline(article)
    if (!compact.matches) {
      const box = active.getBoundingClientRect()
      if (box.top < 80 || box.bottom > innerHeight) {
        byId('sidebar').scrollTop = active.offsetTop - innerHeight / 2
      }
    }
  }
  const heading = target?.closest('article') ? target : article
  if (location.hash) {
    heading.tabIndex = -1
    heading.focus({ preventScroll: true })
  }
  if (heading === article) scrollTo(0, 0)
  else heading.scrollIntoView({ block: 'start' })
  markSection()
}

function normalize(text) {
  return text.toLowerCase().replaceAll('ё', 'е').replaceAll('призма', 'prisma')
    .replaceAll('4к', '4k').replaceAll('андроид', 'android')
    .replace(/\s+/g, ' ').trim()
}

function indexPage(article) {
  const entries = []
  const page = chapterLink(article).textContent
  const supplemental = ['memory', 'license', 'project', 'guide'].includes(article.id)
  for (const child of article.children) {
    if (child.matches('h1,h2,h3,h4')) {
      entries.push({
        id: child.id || article.id,
        title: child.textContent,
        page,
        supplemental,
        label: normalize(child.textContent + ' ' + page),
        content: '',
      })
    } else if (!child.matches('.shortcuts')) {
      entries.at(-1).content += ' ' + normalize(child.textContent)
    }
  }
  return entries
}

const index = articles.flatMap(indexPage)

function search() {
  const phrase = normalize(query.value)
  chapters.hidden = Boolean(phrase)
  results.hidden = !phrase
  results.replaceChildren()
  const feedback = byId('feedback')
  feedback.textContent = ''
  if (!phrase) return

  const terms = phrase.split(' ')
  const hits = []
  for (const entry of index) {
    const haystack = entry.label + entry.content
    if (!terms.every(term => haystack.includes(term))) continue
    const rank = terms.reduce((sum, term) => sum + Number(entry.label.includes(term)), 0)
    hits.push({ ...entry, rank: rank - (entry.supplemental ? 1 : 0) })
  }
  hits.sort((a, b) => b.rank - a.rank)
  feedback.textContent = hits.length
    ? 'Найдено разделов · ' + hits.length
    : 'Совпадений нет. Попробуйте «кэш», «4K» или «порт».'
  for (const item of hits) {
    const link = makeLink(item.id, item.title, item.page === item.title ? '' : item.page)
    results.append(link)
  }
}

function addCodeTools(pre) {
  const code = pre.querySelector('code')
  if (!code) return
  const block = document.createElement('div')
  block.className = 'code-block'
  const controls = document.createElement('div')
  controls.className = 'code-tools'
  controls.textContent = code.className.replace('language-', '').toUpperCase()
  const copy = document.createElement('button')
  copy.type = 'button'
  copy.textContent = 'Скопировать'
  copy.setAttribute('aria-live', 'polite')
  copy.onclick = async () => {
    try {
      await navigator.clipboard.writeText(code.textContent.trimEnd())
      copy.textContent = 'Скопировано'
    } catch {
      const range = document.createRange()
      range.selectNodeContents(code)
      const selection = getSelection()
      selection.removeAllRanges()
      selection.addRange(range)
      copy.textContent = 'Выделено для копирования'
    }
    setTimeout(() => {
      copy.textContent = 'Скопировать'
    }, 2200)
  }
  controls.append(copy)
  pre.replaceWith(block)
  block.append(controls, pre)
  pre.tabIndex = 0
}

// When opened on another device, links to the panel should lead back to the
// server that provided this guide. Keep the examples and offline file intact.
if (location.pathname === '/docs/' || location.pathname === '/docs') {
  for (const link of document.querySelectorAll('article a[href^="http://127.0.0.1:8090/"]')) {
    const url = new URL(link.href)
    link.href = url.pathname + url.search + url.hash
  }
}

for (const table of document.querySelectorAll('table')) {
  const headings = [...table.querySelectorAll('th')].map(cell => cell.textContent)
  if (headings.length > 3) table.classList.add('wide')
  for (const row of table.tBodies[0].rows) {
    for (const cell of row.cells) cell.dataset.heading = headings[cell.cellIndex]
  }
}
document.querySelectorAll('pre').forEach(addCodeTools)

byId('menu').onclick = () => setMenu(!root.classList.contains('menu-open'))
byId('lookup').onclick = focusSearch
byId('print').onclick = () => window.print()
theme.onclick = () => {
  setTheme(root.dataset.theme === 'dark' ? 'light' : 'dark')
  try {
    localStorage.setItem('crab-guide-theme', root.dataset.theme)
  } catch {
    // The theme still applies until the next reload.
  }
}
query.oninput = search
query.onkeydown = event => {
  if (event.key === 'Enter' && query.value) results.querySelector('a')?.click()
  if (event.key === 'ArrowDown' && query.value) {
    event.preventDefault()
    results.querySelector('a')?.focus()
  }
}
document.addEventListener('keydown', event => {
  if (event.key === '/' && event.target !== query && !event.ctrlKey && !event.metaKey && !event.altKey) {
    event.preventDefault()
    focusSearch()
  }
  if (event.key === 'Escape') {
    if (query.value) {
      query.value = ''
      search()
      query.focus()
    } else if (root.classList.contains('menu-open')) {
      setMenu(false)
      byId('menu').focus()
    } else if (event.target === query) {
      current.focus({ preventScroll: true })
    }
  }
})
document.addEventListener('click', event => {
  const link = event.target.closest('a[href^="#"]')
  if (link && link.hash === location.hash) {
    event.preventDefault()
    route()
  }
})
compact.addEventListener('change', () => setMenu(false))
window.addEventListener('hashchange', route)
window.addEventListener('scroll', markSection, { passive: true })
setTheme(initialTheme())
root.classList.add('ready')
document.querySelector('.tools').hidden = false
document.querySelector('.search').hidden = false
route()
