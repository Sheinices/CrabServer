'use strict'

// Keep credentials out of the shared settings draft and browser storage.
const securityPanel = (() => {
  const panel = $('security-settings')
  const content = $('security-content')
  const error = $('security-error')
  const views = $('security-views')
  const reload = $('security-reload')
  const tabs = Array.from(views.querySelectorAll('button'))
  const say = (ru, en) => panelLanguage === 'en' ? en : ru
  const roles = {
    viewer: say('Только просмотр', 'Viewer'),
    user: say('Пользователь', 'User'),
    admin: say('Администратор', 'Administrator'),
  }
  const failures = {
    'invalid credentials': say('Проверьте пароль и код подтверждения.', 'Check your password and verification code.'),
    'access denied': say('Недостаточно прав для этой операции.', 'You do not have permission for this change.'),
    'invalid username': say('Уберите лишние пробелы и двоеточие из логина.', 'Remove colons and leading or trailing spaces from the username.'),
    'username already exists': say('Такой логин уже есть.', 'That username is taken.'),
    'device name already exists': say('У этого пользователя уже есть устройство с таким именем.', 'That user already has a device with this name.'),
    'invalid device name': say('Введите название устройства.', 'Enter a device name.'),
    'use at least 12 characters and at most 1024 bytes': say('Пароль должен содержать не менее 12 символов.', 'Use a password of at least 12 characters.'),
    'start two-factor setup again': say('Время истекло. Начните настройку заново.', 'Setup expired. Start again.'),
    'stream limit must be between 0 and 100': say('Укажите лимит от 0 до 100.', 'Use a limit from 0 to 100.'),
    'session limit reached': say('Достигнут лимит сеансов.', 'The session limit has been reached.'),
    'unknown account': say('Пользователь уже удалён. Обновите список.', 'The user was removed. Refresh this list.'),
    'unknown device': say('Ключ уже отозван. Обновите список.', 'This key was revoked. Refresh this list.'),
    'unknown browser session': say('Сеанс уже завершён.', 'This session has ended.'),
  }
  let section = 'users'
  let data
  let active = false
  let busy = false
  let editing = false
  let secret = false
  let recovery = false
  let confirmingFactor = false
  let revision = 0

  const time = value => new Date(value * 1000).toLocaleString(panelLocale, {
    day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit',
  })

  function button(text, fn, style = '') {
    const control = node('button', 'btn ' + style, text)
    control.type = 'button'
    if (fn) control.onclick = () => run(fn)
    return control
  }

  function showError(reason) {
    error.textContent = failures[reason.message] || reason.message
    error.hidden = false
    error.scrollIntoView({ block: 'nearest' })
  }

  function sync() {
    for (const tab of tabs) {
      tab.setAttribute('aria-pressed', String(tab.dataset.section === section))
      tab.disabled = busy || recovery
    }
    reload.hidden = editing || secret || !data?.managed
    reload.disabled = busy
    content.setAttribute('aria-busy', String(busy))
    $('tab-security').classList.toggle('changed', editing || secret)
  }

  async function run(task) {
    if (busy) return
    busy = true
    error.hidden = true
    sync()
    try {
      await task()
    } catch (reason) {
      if (active) showError(reason)
    } finally {
      busy = false
      sync()
    }
  }

  function clear() {
    closeActiveSelect(false)
    content.replaceChildren()
    error.hidden = true
    editing = secret = recovery = false
    sync()
  }

  function heading(title, hint, primary) {
    const top = node('div', 'security-heading')
    const text = node('div')
    text.append(node('h2', '', title))
    if (hint) text.append(node('p', 'hint', hint))
    top.append(text)
    if (primary) top.append(primary)
    content.append(top)
  }

  function row(title, detail, state, info, primary) {
    const line = node('div', 'security-line')
    const about = node('div')
    about.append(node('strong', '', title), node('p', 'hint', detail))
    const status = node('div')
    status.append(node('span', '', state))
    if (info) status.append(node('p', 'hint', info))
    line.append(about, status)
    if (primary) line.append(primary)
    content.append(line)
    return line
  }

  function field(form, title, name, type, value = '', hint = '') {
    const box = node('div', 'security-field')
    const element = node(type === 'select' ? 'select' : 'input')
    element.id = 'security-' + name
    element.name = name
    element.required = true
    const caption = node('label', '', title)
    caption.htmlFor = element.id
    if (type !== 'select') {
      element.type = type
      element.value = value
      element.autocomplete = type === 'password' ? 'current-password' : 'off'
    }
    box.append(caption, element)
    if (hint) {
      const note = node('small', 'hint', hint)
      note.id = element.id + '-hint'
      element.setAttribute('aria-describedby', note.id)
      box.append(note)
    }
    form.append(box)
    return element
  }

  function roleSelect(form, original, allowed) {
    const select = field(form, say('Права доступа', 'Permissions'), 'role', 'select')
    for (const value of allowed) select.add(new Option(roles[value], value))
    select.value = original
    return select
  }

  function actions(form, submitText, send, danger, back = render) {
    const footer = node('div', 'security-actions')
    const submit = button(submitText, null, 'primary')
    submit.type = 'submit'
    footer.append(button(tr('Отмена'), back), submit)
    if (danger) footer.prepend(danger)
    form.append(footer)
    form.onsubmit = event => {
      event.preventDefault()
      if (busy) return
      submit.disabled = true
      run(send).finally(() => {
        submit.disabled = false
      })
    }
    content.append(form)
    form.querySelector('input:enabled, select:enabled')?.focus()
  }

  async function load() {
    const id = ++revision
    if (!data) {
      clear()
      content.append(node('p', 'hint', tr('Загрузка…')))
    }
    const result = await request('/security')
    if (!active || id !== revision) return
    data = result
    render()
  }

  async function update(body, success) {
    const result = await request('/security', body)
    if (result.login_required) {
      clear()
      location.replace('/login#settings/security')
      return
    }
    await load()
    if (success) message(success)
  }

  function users() {
    const add = button(say('Добавить пользователя', 'Add user'), () => editUser(), 'primary')
    heading(say('Учётные записи', 'Accounts'),
      say('Зритель смотрит библиотеку. Пользователь также управляет раздачами. Администратор меняет настройки и права.',
        'Viewers can watch saved titles. Users can also manage torrents. Administrators control the server and access.'),
      data.writable ? add : null)
    for (const account of data.accounts) {
      const current = account.name === server.account
      const title = account.name + (current ? say(' (вы)', ' (you)') : '')
      const limit = account.max_streams || '∞'
      const status = account.disabled ? say('Отключён', 'Disabled') : roles[account.role]
      const summary = say('Просмотры ', 'Streams ') + account.streams + ' / ' + limit
      const detail = [
        say('Ключей ', 'Keys ') + account.devices.length,
        account.totp ? say('Второй фактор включён', 'Two-step sign-in on') : '',
      ].filter(Boolean).join(' · ')
      const edit = button(say('Изменить', 'Edit'), () => editUser(account), 'small-btn')
      edit.setAttribute('aria-label', edit.textContent + ' · ' + account.name)
      const line = row(title, detail, status, summary, data.writable ? edit : null)
      line.classList.toggle('inactive', account.disabled)
    }
  }

  function editUser(account) {
    clear()
    editing = true
    const current = account?.name === server.account
    const form = node('form', 'security-edit')
    const title = account ? account.name : say('Новый пользователь', 'New user')
    heading(title, account && say('При смене пароля все сеансы и ключи этого пользователя будут отозваны.',
      'Changing the password revokes all sessions and device keys for this user.'))
    const login = field(form, tr('Логин'), 'name', 'text', account?.name)
    login.maxLength = 64
    login.autocomplete = 'username'
    login.disabled = Boolean(account)
    const role = roleSelect(form, account?.role || 'viewer', Object.keys(roles))
    role.disabled = current
    const max = field(form, say('Одновременные просмотры', 'Concurrent streams'), 'limit', 'number',
      account?.max_streams || 0, say('0 снимает ограничение. От 1 до 100 задаёт лимит на всю учётную запись.',
        'Use 0 for unlimited, or 1 to 100 across all devices on this account.'))
    max.min = 0
    max.max = 100
    let enabled
    if (account && !current) {
      enabled = field(form, say('Доступ', 'Access'), 'enabled', 'select')
      enabled.add(new Option(say('Разрешён', 'Enabled'), 'yes'))
      enabled.add(new Option(say('Отключён', 'Disabled'), 'no'))
      enabled.value = account.disabled ? 'no' : 'yes'
    }
    const password = field(form, account ? say('Новый пароль', 'New password') : tr('Пароль'),
      'password', 'password', '', say('Не менее 12 символов.', 'Use at least 12 characters.'))
    password.required = !account
    password.autocomplete = 'new-password'
    password.minLength = 12
    password.maxLength = 256
    if (account) password.placeholder = say('Оставьте пустым, чтобы сохранить пароль', 'Leave blank to keep this password')
    const previous = current ? field(form, say('Действующий пароль', 'Current password'),
      'previous', 'password', '', say('Нужен при смене пароля.', 'Required to change your password.')) : null
    if (previous) {
      previous.required = false
      password.oninput = () => { previous.required = Boolean(password.value) }
    }
    const remove = account && !current && button(tr('Удалить'), async () => {
      if (await ask({
        heading: say('Удалить учётную запись?', 'Delete account?'),
        body: account.name + say(' потеряет доступ со всех устройств. Раздачи сохранятся.',
          ' will lose access on every device. Saved torrents will remain.'),
        okLabel: tr('Удалить'),
        danger: true,
      })) {
        await update({ action: 'remove', name: account.name }, say('Пользователь удалён', 'Account removed'))
      }
    }, 'danger-btn')
    actions(form, tr('Сохранить'), async () => {
      const body = {
        action: account ? 'update' : 'create',
        name: login.value.trim(),
        role: role.value,
        max_streams: Number(max.value),
      }
      if (account) body.disabled = enabled?.value === 'no'
      if (password.value) {
        body.password = password.value
        if (previous) body.current_password = previous.value
      }
      await update(body, say('Права сохранены', 'Access saved'))
    }, remove)
    sync()
  }

  function devices() {
    const issue = button(say('Выдать ключ', 'Issue key'), newKey, 'primary')
    heading(say('Ключи плееров', 'Player keys'),
      say('Для каждой приставки или приложения создайте отдельный ключ. Его можно отозвать во время просмотра.',
        'Create a separate key for each player or device. Revoking a key also stops playback.'),
      data.writable ? issue : null)
    let count = 0
    for (const account of data.accounts) {
      for (const device of account.devices) {
        count++
        const active = data.sessions.find(s => s.device === device.id)
        const detail = account.name + ' · ' + roles[device.role]
        const last = active ? time(active.seen) : say('Создан ', 'Issued ') + time(device.created)
        const revoke = button(say('Отозвать', 'Revoke'), async () => {
          if (await ask({
            heading: say('Отозвать ключ?', 'Revoke this key?'),
            body: device.name + say(' потеряет доступ. Для повторного подключения понадобится новый ключ.',
              ' will lose access. A new key will be needed to reconnect.'),
            okLabel: say('Отозвать', 'Revoke'),
            danger: true,
          })) {
            await update({ action: 'revoke', name: account.name, id: device.id }, say('Ключ отозван', 'Key revoked'))
          }
        }, 'danger-btn small-btn')
        row(device.name, detail, active?.ip || say('Нет сеанса', 'No session'), last, data.writable ? revoke : null)
      }
    }
    if (!count) content.append(node('p', 'security-empty', say('Пока нет выданных ключей.', 'No keys have been issued.')))
  }

  function newKey() {
    clear()
    editing = true
    heading(say('Подключить плеер', 'Connect a player'),
      say('Ключ не даёт прав администратора. Для поиска и добавления новых раздач выберите роль «Пользователь».',
        'Keys never grant administrator access. Choose User to allow new torrents to be added.'))
    const form = node('form', 'security-edit')
    const user = field(form, say('Учётная запись', 'Account'), 'user', 'select')
    const available = data.accounts.filter(a => !a.disabled)
    for (const item of available) user.add(new Option(item.name, item.name))
    user.value = server.account
    const label = field(form, say('Название устройства', 'Device name'), 'label', 'text')
    label.maxLength = 64
    label.placeholder = say('SberBox в гостиной', 'Living room TV')
    const role = roleSelect(form, 'viewer', ['viewer', 'user'])
    function syncRoles() {
      const limited = available.find(item => item.name === user.value)?.role === 'viewer'
      role.options[1].disabled = limited
      if (limited) role.value = 'viewer'
      role.disabled = limited
    }
    user.onchange = syncRoles
    syncRoles()
    actions(form, say('Выдать ключ', 'Issue key'), async () => {
      const result = await request('/security', {
        action: 'issue',
        name: user.value,
        label: label.value.trim(),
        role: role.value,
      })
      clear()
      secret = true
      heading(label.value.trim(), say('Скопируйте ключ сейчас. Сервер больше его не покажет.',
        'Copy the key now. The server will not display it again.'))
      const credentials = node('div', 'security-credentials')
      for (const [name, value] of [
        [say('Адрес сервера', 'Server URL'), location.origin],
        [tr('Логин'), result.name],
        [say('Ключ вместо пароля', 'Key to use as password'), result.token],
      ]) {
        const entry = node('div', 'security-copy')
        const text = node('div')
        text.append(node('span', 'hint', name), node('code', '', value))
        const copyItem = button(say('Копировать', 'Copy'), () => copy(value), 'small-btn')
        copyItem.setAttribute('aria-label', copyItem.textContent + ' · ' + name)
        entry.append(text, copyItem)
        credentials.append(entry)
      }
      content.append(credentials, node('p', 'hint',
        say('В PRISMA, Lampa или VoKino введите адрес, логин и ключ в поле пароля. Для API используйте Bearer.',
          'In clients with password support, enter the URL, username and key as the password. API clients can use Bearer.')))
      const done = button(say('Ключ сохранён', 'I saved the key'), load, 'primary')
      content.append(done)
      done.focus()
    })
    label.focus()
    sync()
  }

  function history() {
    heading(say('Сеансы', 'Sessions'),
      say('Время последнего запроса указано в вашем часовом поясе. Список обновляется по кнопке «Обновить».',
        'Last activity uses your local time. Choose Refresh to update this list.'))
    for (const session of data.sessions) {
      const account = data.accounts.find(a => a.name === session.user)
      const device = account?.devices.find(d => d.id === session.device)
      const title = session.user + ' · ' + (device?.name || session.client)
      const kind = {
        basic: 'HTTP Basic',
        browser: session.current ? say('Этот браузер', 'This browser') : say('Веб-панель', 'Web panel'),
        device: say('Ключ устройства', 'Device key'),
      }[session.kind]
      let close
      if (session.kind === 'browser' && !session.current && data.writable) {
        close = button(say('Завершить', 'Sign out'), async () => {
          if (await ask({
            heading: say('Завершить сеанс?', 'End this session?'),
            body: title + ' · ' + session.ip,
            okLabel: say('Завершить', 'Sign out'),
            danger: true,
          })) {
            await update({ action: 'disconnect', id: session.id }, say('Сеанс завершён', 'Session ended'))
          }
        }, 'small-btn')
      }
      row(title, kind, session.ip, time(session.seen), close)
    }

    heading(say('История входов', 'Sign-in history'),
      say('Последние 256 событий. При ошибке логин не записывается.',
        'Most recent 256 events. Failed sign-ins omit the username.'))
    const limit = 20
    let shown = 0
    const more = button(say('Показать ещё', 'Show more'), showNext, 'small-btn')
    function showNext() {
      more.remove()
      for (const attempt of data.history.slice(shown, shown + limit)) {
        const result = attempt.success ? say('Вход выполнен', 'Signed in') : say('Ошибка входа', 'Failed sign-in')
        const visitor = attempt.user || say('Неизвестный пользователь', 'Unknown account')
        const line = row(visitor, attempt.client, attempt.ip, time(attempt.at))
        line.append(node('span', attempt.success ? 'security-ok' : 'security-failed', result))
      }
      shown += limit
      if (data.history.length > shown) content.append(more)
    }
    showNext()
  }

  function factor() {
    const current = data.accounts.find(item => item.name === server.account)
    if (!current) return
    const enabled = current.totp
    const name = enabled ? say('Двухфакторный вход включён', 'Two-step sign-in is on')
      : say('Защитить вход в панель', 'Protect your account')
    heading(name, say('После пароля понадобится код из приложения-аутентификатора. Для плееров этой учётной записи используйте отдельные ключи.',
      'After your password you will need an authenticator code. Connect your players using individual device keys.'))
    if (!data.writable) return
    const form = node('form', 'security-edit narrow')
    const password = field(form, tr('Пароль'), 'password', 'password')
    password.autocomplete = 'current-password'
    if (enabled) {
      const code = field(form, say('Текущий или запасной код', 'Current or recovery code'), 'code', 'text')
      code.autocomplete = 'one-time-code'
      actions(form, say('Отключить второй фактор', 'Turn off two-step sign-in'), async () => {
        await update({ action: 'disable_totp', password: password.value, code: code.value.trim() })
      }, null, () => choose('users'))
    } else {
      actions(form, say('Получить QR-код', 'Show QR code'), async () => {
        const setup = await request('/security', { action: 'begin_totp', password: password.value })
        password.value = ''
        enroll(setup)
      }, null, () => choose('users'))
    }
  }

  function enroll(setup) {
    clear()
    secret = true
    heading(say('Подключите аутентификатор', 'Connect your authenticator'),
      say('Отсканируйте QR-код или введите ключ вручную. Для подтверждения есть пять минут.',
        'Scan the QR code or enter the key manually. Complete this step in five minutes.'))
    const box = node('div', 'security-enroll')
    const image = node('canvas')
    image.setAttribute('role', 'img')
    image.setAttribute('aria-label', say('QR-код для аутентификатора', 'Authenticator QR code'))
    image.width = image.height = (setup.qr.length + 8) * 6
    const context = image.getContext('2d')
    context.fillStyle = 'rgb(252, 253, 254)'
    context.fillRect(0, 0, image.width, image.height)
    context.fillStyle = 'rgb(14, 23, 30)'
    for (const [y, line] of setup.qr.entries()) {
      for (let x = 0; x < line.length; x++) {
        if (line[x] === '1') context.fillRect((x + 4) * 6, (y + 4) * 6, 6, 6)
      }
    }
    const form = node('form', 'security-edit narrow')
    form.append(node('code', 'security-secret', setup.secret))
    const code = field(form, say('Код из шести цифр', 'Six-digit code'), 'code', 'text')
    code.autocomplete = 'one-time-code'
    code.inputMode = 'numeric'
    code.pattern = '[0-9]{6}'
    code.maxLength = 6
    actions(form, say('Подтвердить', 'Confirm'), async () => {
      let result
      confirmingFactor = true
      try {
        result = await request('/security', { action: 'enable_totp', code: code.value })
      } finally {
        confirmingFactor = false
      }
      clear()
      secret = recovery = true
      heading(say('Сохраните запасные коды', 'Save the recovery codes'),
        say('Каждый код можно использовать один раз вместо кода из приложения. После сохранения войдите заново.',
          'Use each code once in place of an authenticator code. Sign in again after saving.'))
      const list = node('div', 'security-codes')
      for (const value of result.recovery_codes) list.append(node('code', '', value))
      const footer = node('div', 'security-actions')
      footer.append(
        button(say('Копировать коды', 'Copy codes'), () => copy(result.recovery_codes.join('\n'))),
        button(say('Коды сохранены, войти', 'Saved, sign in'), signInAgain, 'primary'),
      )
      content.append(list, footer)
    })
    box.append(image, form)
    content.append(box)
    code.focus()
  }

  function render() {
    clear()
    views.hidden = !data.managed
    if (!data.managed) {
      if (data.enabled) {
        heading(say('Вход через приложение', 'Managed by the app'),
          say('Логин и пароль задаются в приложении, которое запустило CrabServer.',
            'The host app manages sign-in credentials for this server.'))
      } else {
        heading(say('Вход по паролю выключен', 'Sign-in is off'),
          say('Для создания пользователей откройте мастер установки, выберите изменение настроек и задайте логин и пароль.',
            'To add users, run the installer, choose to change settings and set a username and password.'))
        const docs = node('a', 'btn', tr('Документация'))
        docs.href = '/docs/#access'
        docs.target = '_blank'
        docs.rel = 'noreferrer'
        content.append(docs)
      }
      return
    }
    if (!data.writable) content.append(node('p', 'hint', tr('Только чтение')))
    const handlers = { users, devices, history, factor }
    handlers[section]()
  }

  function signInAgain() {
    clear()
    location.replace('/login#settings/security')
  }

  async function confirmLeave() {
    if (confirmingFactor) return false
    if (recovery) {
      const saved = await ask({
        heading: say('Сохранили запасные коды?', 'Have you saved the recovery codes?'),
        body: say('Коды показываются один раз. После закрытия потребуется войти заново.',
          'These codes are shown once. You will need to sign in again after closing.'),
        okLabel: say('Коды сохранены, войти', 'Saved, sign in'),
      })
      if (saved) signInAgain()
      return false
    }
    if (!editing && !secret) return true
    return ask({
      heading: say('Закрыть без сохранения?', 'Close without saving?'),
      body: secret
        ? say('Секретные данные исчезнут с экрана.', 'Secret values will disappear from this screen.')
        : say('Введённые данные будут потеряны.', 'Your edits will be lost.'),
      okLabel: tr('Закрыть'),
    })
  }

  async function choose(next) {
    if (!await confirmLeave()) return
    section = next
    if (next === 'history') await load()
    else render()
  }

  for (const tab of tabs) tab.onclick = () => run(() => choose(tab.dataset.section))
  reload.onclick = () => run(load)

  $('nav-logout').onclick = action(async () => {
    if (recovery || confirmingFactor) {
      await confirmLeave()
      return
    }
    if (hasPendingSettings() && !await ask({
      heading: tr('Выйти без сохранения?'),
      body: tr('В настройках остались изменения. При выходе они будут потеряны.'),
      okLabel: tr('Выйти'),
    })) return
    await request('/auth/logout', {})
    for (const tab of settingsTabs) tab.classList.remove('changed')
    location.replace('/login')
  })

  return {
    get holdingSecret() {
      return recovery || confirmingFactor
    },
    get pending() {
      return active && (editing || secret)
    },
    async canLeave() {
      if (busy) return false
      return confirmLeave()
    },
    activate(visible) {
      if (visible === active) return
      active = visible
      if (visible) {
        run(load)
      } else {
        revision++
        data = null
        clear()
      }
    },
  }
})()

