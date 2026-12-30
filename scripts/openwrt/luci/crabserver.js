'use strict';
'require view';
'require fs';
'require ui';

// luci-app-crabserver uses only the individual actions listed in acl.json.
async function service(action) {
	const result = await fs.exec('/etc/init.d/crabserver', [ action ]);
	if (result.code !== 0)
		throw new Error('Проверьте службу CrabServer и системный журнал OpenWrt.');

	return result.stdout;
}

async function status() {
	return JSON.parse(await service('webinfo'));
}

async function copyAddress(input, button) {
	let copied = false;
	try {
		if (navigator.clipboard) {
			await navigator.clipboard.writeText(input.value);
			copied = true;
		} else {
			input.select();
			copied = document.execCommand('copy');
		}
	} catch {
		// Plain HTTP and some browsers restrict clipboard access.
	}

	if (!copied)
		input.select();
	button.textContent = copied ? 'Скопировано' : 'Адрес выделен';
	clearTimeout(button.resetLabel);
	button.resetLabel = setTimeout(() => {
		button.textContent = 'Скопировать';
	}, 2500);
}

const rowStyle = 'display:flex;align-items:center;flex-wrap:wrap;gap:.6em;margin:.8em 0';

function addressRow(address, label, openPanel) {
	const input = E('input', {
		'type': 'text',
		'readonly': '',
		'aria-label': 'Адрес ' + label,
		'style': 'width:26em;max-width:100%;min-width:0',
		'value': address,
		'click': ev => ev.currentTarget.select()
	});
	const row = E('div', { 'style': rowStyle }, [
		input,
		E('button', {
			'class': 'btn cbi-button-neutral',
			'aria-label': 'Скопировать адрес ' + label,
			'aria-live': 'polite',
			'click': ev => copyAddress(input, ev.currentTarget)
		}, 'Скопировать')
	]);
	if (openPanel) {
		row.appendChild(E('a', {
			'class': 'btn cbi-button-action',
			'href': address,
			'target': '_blank',
			'rel': 'noopener noreferrer'
		}, 'Открыть панель'));
	}
	return row;
}

function connection(info) {
	const content = [ E('h3', info.player_address ? 'Панель CrabServer' : 'Адрес подключения') ];

	if (info.address) {
		content.push(addressRow(info.address, 'панели CrabServer', info.running));
		if (!info.running)
			content.push(E('p', 'Адрес станет доступен после запуска службы.'));
		else if (info.access === 'open' && info.player_address)
			content.push(E('p', 'Просмотр без входа. Для управления нажмите «Войти» в панели CrabServer.'));
		else if (info.lite)
			content.push(E('p', 'Для входа в панель используйте логин admin и ключ, полученный при установке.'));

		if (info.player_address) {
			content.push(E('h3', 'PRISMA и другие плееры'));
			content.push(addressRow(info.player_address, 'плеера', false));
			content.push(E('p', 'В настройках TorrServer укажите адрес вместе с http:// и отключите авторизацию.'));
		} else if (info.access === 'open' || info.access === 'players') {
			content.push(E('p', 'Не удалось определить частную подсеть LAN. Пока доступны только HTTPS и вход по паролю.'));
		}
	} else {
		content.push(E('p', 'Для ссылки нужны частный IPv4 интерфейса LAN и фиксированный порт от 1 до 65535.'));
	}

	if (info.configured !== info.address) {
		content.push(E('p', info.configured
			? 'После перезапуска службы адрес изменится на ' + info.configured
			: 'После перезапуска ссылка будет недоступна.'));
	}
	return E('div', { 'class': 'cbi-section' }, content);
}

const accessOptions = {
	open: 'Просмотр и плееры без входа',
	players: 'Вход только в панель',
	login: 'Вход в панель и плееры по HTTPS'
};

function accessSection(info, update) {
	const heading = 'Доступ в домашней сети';
	const current = info.configured_access;
	const content = [ E('h3', heading) ];
	if (!L.hasViewPermission()) {
		content.push(E('p', accessOptions[info.access] || 'Вход обязателен'));
		return E('div', { 'class': 'cbi-section' }, content);
	}

	const choices = Object.entries(accessOptions).map(([ value, label ]) =>
		E('option', { 'value': value }, label));
	if (current === 'legacy')
		choices.unshift(E('option', { 'value': 'legacy', 'disabled': '' }, 'Вход обязателен · прежние настройки'));

	const select = E('select', { 'aria-label': heading, 'style': 'max-width:100%' }, choices);
	const hint = E('p', { 'aria-live': 'polite' });
	const apply = E('button', {
		'class': 'btn cbi-button-apply',
		'click': () => update('access_' + select.value)
	}, 'Применить');

	function describe() {
		apply.disabled = select.value === current && current === info.access;
		hint.textContent = select.value === 'login' || select.value === 'legacy'
			? 'Используйте существующие учётные данные CrabServer. При переходе на HTTPS измените адрес в плеере.'
			: 'Устройства LAN смогут смотреть и добавлять торренты по HTTP без пароля и шифрования. ' +
				'По умолчанию это смогут делать и сайты с доступом к LAN, кроме запрещённых WAF.';
	}

	select.value = current;
	select.addEventListener('change', describe);
	describe();
	content.push(E('div', { 'style': rowStyle }, [ select, apply ]), hint);
	content.push(E('p', 'Управление всегда требует входа. Пароли и ключи сохраняются.' +
		(info.running ? ' Смена режима перезапустит CrabServer и прервёт воспроизведение.' : '')));
	return E('div', { 'class': 'cbi-section' }, content);
}

const updater = '/usr/libexec/crabserver-update';
const updatePhases = {
	checking: 'Проверяем выпуск на GitHub…',
	downloading: 'Скачиваем архив…',
	verifying: 'Проверяем SHA-256, архитектуру и версию…',
	quiet: 'Проверяем, что нет активных подключений…',
	waiting: 'Ждём завершения просмотра. Закройте плеер и вкладки панели CrabServer. Через два часа установка отменится.',
	installing: 'Устанавливаем обновление и проверяем запуск…'
};
const updateErrors = {
	unavailable: 'Не удалось прочитать версию. Проверьте подключение накопителя и файлы CrabServer.',
	network: 'Не удалось получить файлы с GitHub. Проверьте доступ в интернет, дату и время роутера.',
	metadata: 'Не удалось проверить сведения о выпуске на GitHub.',
	integrity: 'Размер или SHA-256 архива не совпадает. Сервер не изменён.',
	archive: 'Не удалось извлечь исполняемый файл. Проверьте свободное место.',
	space: 'Недостаточно места на накопителе для безопасной замены файла.',
	incompatible: 'Архитектура, версия или вариант сервера не совпадают.',
	changed: 'Выпуск, настройки или состояние службы изменились. Проверьте обновления ещё раз.',
	busy: 'Установка отменена из-за активных подключений. Повторите после просмотра.',
	interrupted: 'Операция прервана. Проверьте службу и повторите проверку.',
	restored: 'Не удалось запустить обновление. Прежняя версия восстановлена.',
	stopped: 'Прежний файл восстановлен, но служба не запустилась. Проверьте системный журнал.',
	recovery: 'Не удалось вернуть прежний файл. Путь к резервной копии указан в системном журнале.'
};

async function updateCommand(action) {
	const result = await fs.exec(updater, [ action ]);
	if (result.code !== 0)
		throw new Error('Проверьте состояние обновления и права в LuCI.');

	if (action === 'status')
		return JSON.parse(result.stdout);
}

function updateSection(lite) {
	const section = E('div', { 'class': 'cbi-section' });
	const writable = L.hasViewPermission();
	let timer;
	let pending = false;

	function actionButton(label, action, style) {
		return E('button', {
			'class': 'btn cbi-button-' + (style || 'neutral'),
			'click': action
		}, label);
	}

	function schedule(seconds) {
		timer = setTimeout(() => {
			if (!section.isConnected)
				return;

			if (document.hidden)
				schedule(15);
			else
				refresh();
		}, seconds * 1000);
	}

	function confirmInstall(offer) {
		const version = offer.tag.replace(/^v/, '');
		ui.showModal('Установить CrabServer ' + version + '?', [
			E('p', 'После завершения просмотра работающая служба кратко перезапустится. ' +
				'Остановленная служба останется выключенной.'),
			E('p', 'Настройки, библиотека и пароли сохранятся. Прошивка роутера останется прежней.'),
			E('div', { 'class': 'right' }, [
				actionButton('Отмена', () => ui.hideModal()), ' ',
				actionButton('Установить', () => {
					ui.hideModal();
					refresh('install', offer);
				}, 'apply')
			])
		]);
	}

	function render(info) {
		const active = updatePhases[info.phase];
		const error = updateErrors[info.phase];
		const content = [ E('h3', 'Обновление CrabServer') ];
		const controls = E('div', { 'style': rowStyle });

		if (info.current) {
			content.push(E('div', { 'style': rowStyle }, [
				E('strong', 'Установлена ' + info.current),
				E('span', (lite ? 'Lite' : 'Full') + ' · ' + info.arch.toUpperCase())
			]));
		}
		if (error)
			content.push(E('p', { 'class': 'alert-message warning', 'role': 'alert' }, error));

		if (active) {
			content.push(E('p', { 'role': 'status' }, active));
			if (writable && (info.phase === 'waiting' || info.phase === 'quiet'))
				controls.appendChild(actionButton('Отменить установку', () => refresh('cancel')));
		} else if (info.current) {
			if (info.phase === 'updated')
				content.push(E('p', { 'role': 'status' }, 'Обновление установлено.'));
			else if (info.phase === 'cancelled')
				content.push(E('p', { 'role': 'status' }, 'Установка отменена.'));

			const version = info.tag.replace(/^v/, '');
			if (info.result === 'available') {
				const size = (info.size / 1048576).toFixed(1).replace('.', ',');
				content.push(E('div', { 'style': rowStyle }, [
					E('strong', 'Доступна ' + version + ' · ' + size + ' МиБ'),
					E('a', {
						'href': 'https://github.com/Sheinices/CrabServer/releases/tag/' + info.tag,
						'target': '_blank',
						'rel': 'noopener noreferrer'
					}, 'Описание выпуска')
				]));
				if (writable && !error)
					controls.appendChild(actionButton('Установить ' + version, () => confirmInstall(info), 'apply'));
			} else if (info.result === 'pending') {
				content.push(E('p', 'Выпуск ' + version + ' готовится. Ожидаем архив и контрольную сумму для вашего роутера.'));
			} else if (info.result === 'current' && info.phase !== 'updated' && !error) {
				content.push(E('p', 'Установлена актуальная версия.'));
			}
			if (writable)
				controls.appendChild(actionButton('Проверить сейчас', () => refresh('check')));
		}
		if (controls.childNodes.length)
			content.push(controls);
		if (info.checked)
			content.push(E('p', 'Последняя проверка · ' + new Date(info.checked * 1000).toLocaleString('ru-RU')));
		content.push(E('p', 'При открытии раздела LuCI проверяет новые выпуски. Установка только после подтверждения.'));
		section.replaceChildren(...content);
	}

	async function refresh(action, offer) {
		if (pending)
			return;

		pending = true;
		clearTimeout(timer);
		section.querySelectorAll('button').forEach(button => button.disabled = true);
		try {
			if (action === 'install') {
				const now = await updateCommand('status');
				if (now.result !== 'available' || now.current !== offer.current ||
					now.tag !== offer.tag || now.digest !== offer.digest || updatePhases[now.phase]) {
					ui.addNotification(null, E('p', updateErrors.changed));
					action = null;
				}
			}
			if (action)
				await updateCommand(action);

			let info = await updateCommand('status');
			if (!action && writable && info.next_check === 0 && !updatePhases[info.phase]) {
				await updateCommand('check');
				info = await updateCommand('status');
			}
			render(info);
			if (updatePhases[info.phase])
				schedule(2);
			else if (writable && info.next_check != null)
				schedule(Math.max(60, info.next_check));
		} catch (error) {
			section.replaceChildren(
				E('h3', 'Обновление CrabServer'),
				E('p', 'Не удалось получить состояние. После установки раздела войдите в LuCI заново.'),
				actionButton('Повторить', () => refresh())
			);
		} finally {
			pending = false;
		}
	}

	section.appendChild(E('h3', 'Обновление CrabServer'));
	section.appendChild(E('p', 'Получаем сведения о версии…'));
	refresh();
	return section;
}

return view.extend({
	load: status,

	render: function(info) {
		const panel = E('div');
		const updates = updateSection(info.lite);

		async function update(action) {
			const buttons = panel.querySelectorAll('button:enabled, select:enabled');
			buttons.forEach(button => button.disabled = true);
			try {
				if (action)
					await service(action);

				const mode = action?.startsWith('access_') ? action.slice(7) : null;
				const expected = mode ? info.running : { start: true, restart: true, stop: false }[action];
				let current = await status();
				const pending = () => (expected != null && current.running !== expected) ||
					(mode && current.access !== mode);
				for (let i = 0; i < 5 && pending(); i++) {
					await new Promise(resolve => setTimeout(resolve, 600));
					current = await status();
				}

				renderState(current);
				if (pending())
					ui.addNotification(null, E('p', 'Состояние службы не изменилось. Проверьте системный журнал OpenWrt.'));
			} catch (error) {
				ui.addNotification(null, E('p', error.message));
			} finally {
				buttons.forEach(button => button.disabled = false);
			}
		}

		function button(label, action, style) {
			return E('button', {
				'class': 'btn cbi-button-' + (style || 'neutral'),
				'click': () => update(action)
			}, label);
		}

		function renderState(current) {
			info = current;
			const controls = E('div', { 'style': rowStyle });
			if (L.hasViewPermission()) {
				if (current.running) {
					controls.appendChild(button('Перезапустить', 'restart', 'action'));
					controls.appendChild(button('Остановить', 'stop', 'negative'));
				} else {
					controls.appendChild(button('Запустить', 'start', 'positive'));
				}
				controls.appendChild(current.autostart
					? button('Отключить автозапуск', 'disable')
					: button('Включить автозапуск', 'enable'));
			}
			controls.appendChild(button('Обновить статус'));

			panel.replaceChildren(
				E('h2', current.lite ? 'CrabServer Lite' : 'CrabServer'),
				connection(current),
				accessSection(current, update),
				E('div', { 'class': 'cbi-section' }, [
					E('h3', 'Служба'),
					E('div', { 'style': rowStyle, 'role': 'status' }, [
						E('strong', current.running ? 'Работает' : 'Остановлена'),
						E('span', current.autostart ? '· Автозапуск включён' : '· Автозапуск выключен')
					]),
					controls
				]),
				updates
			);
		}

		renderState(info);
		return panel;
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
