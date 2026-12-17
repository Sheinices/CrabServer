'use strict'

const byId = id => document.getElementById(id)
const form = document.querySelector('form')
const problem = byId('problem')
const language = byId('language')
const code = byId('code')
const submit = byId('submit')
const labels = Array.from(form.querySelectorAll('[data-en]'), node => [node, node.textContent.trim()])
let english = false

try {
  english = localStorage.getItem('crabserver-language') === 'en'
  document.documentElement.dataset.theme = localStorage.getItem('crabserver-theme') || 'dark'
} catch {
  // The form also works with storage disabled.
}

function text(ru, en) {
  return english ? en : ru
}

function translate() {
  document.documentElement.lang = english ? 'en' : 'ru'
  document.title = text('Вход в CrabServer', 'Sign in to CrabServer')
  language.textContent = text('English', 'Русский')
  language.lang = english ? 'ru' : 'en'
  byId('heading').textContent = code.required
    ? text('Подтвердите вход', 'Verify your sign-in')
    : text('Вход в панель', 'Sign in')
  for (const [node, ru] of labels) node.textContent = text(ru, node.dataset.en)
}

language.onclick = () => {
  english = !english
  try {
    localStorage.setItem('crabserver-language', english ? 'en' : 'ru')
  } catch {
    // Keep the selected language for this visit.
  }
  translate()
  problem.hidden = true
}

function challenge(second) {
  byId('credentials').hidden = second
  byId('factor').hidden = !second
  byId('back').hidden = !second
  code.required = second
  code.value = ''
  problem.hidden = true
  translate()
  if (second) {
    code.focus()
  } else {
    byId('password').value = ''
    byId('username').focus()
  }
}

byId('back').onclick = () => challenge(false)
byId('address').textContent = location.host
translate()

form.onsubmit = async event => {
  event.preventDefault()
  if (submit.disabled) return
  submit.disabled = true
  byId('back').disabled = true
  problem.hidden = true
  try {
    const response = await fetch('/auth/login', {
      method: 'POST',
      cache: 'no-store',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({
        name: byId('username').value,
        password: byId('password').value,
        code: code.value.trim(),
      }),
    })
    if (response.ok) {
      const result = await response.json()
      if (result.second_factor) {
        challenge(true)
      } else {
        form.reset()
        location.replace('/' + (location.hash.startsWith('#settings') ? location.hash : ''))
      }
      return
    }
    if (response.status === 401) {
      problem.textContent = code.required
        ? text('Код не подошёл. Введите новый код.', 'That code did not work. Enter a new one.')
        : text('Проверьте логин и пароль.', 'Check your username and password.')
      const field = code.required ? code : byId('password')
      field.focus()
      field.select()
    } else if (response.status === 403 || response.status === 429) {
      problem.textContent = text('Доступ ограничен. Проверьте правила WAF или повторите позже.',
        'Access restricted. Check WAF rules or try again later.')
    } else {
      problem.textContent = text('Не удалось войти. Повторите позже.', 'Sign-in failed. Try again later.')
    }
    problem.hidden = false
  } catch {
    problem.textContent = text('Потеряно соединение с сервером.', 'Connection to the server lost.')
    problem.hidden = false
  } finally {
    submit.disabled = false
    byId('back').disabled = false
  }
}

window.addEventListener('pageshow', event => {
  if (event.persisted) {
    form.reset()
    challenge(false)
  }
})
