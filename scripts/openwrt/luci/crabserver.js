'use strict';
'require view';
'require fs';
'require ui';

// luci-app-crabserver uses only the individual init actions listed in acl.json.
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

return view.extend({
	load: status,

	render: function(info) {
		const panel = E('div');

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
				])
			);
		}

		renderState(info);
		return panel;
	},

	handleSaveApply: null,
	handleSave: null,
	handleReset: null
});
