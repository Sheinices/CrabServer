const assert = require('node:assert/strict')

// Only called with the disposable server created for the PRISMA test.
module.exports = async function checkSettings(page, base) {
  const get = async () => {
    const response = await fetch(base + '/gst/settings')
    assert.equal(response.status, 200)
    return response.json()
  }
  const initial = await get()
  const panel = page.locator('#gst-settings')
  const field = name => panel.locator('[name="' + name + '"]')
  const general = page.locator('#tab-general')
  const notice = text => page.locator('#toast').filter({ hasText: text }).waitFor()

  await page.goto(base + '/#settings/gstreamer')
  await panel.waitFor()
  const names = await panel.locator('[name]').evaluateAll(inputs => inputs.map(input => input.name))
  assert.deepEqual(names.sort(), Object.keys(initial.config).sort())
  assert(await field('GPUToneMapping').isDisabled())
  const capabilities = (await (await fetch(base + '/gst/echo')).json()).capabilities
  const compensation = field('DownmixCompensation')
  assert.equal(await compensation.isEnabled(), Boolean(capabilities.downmix_compensation))
  if (capabilities.downmix_compensation) {
    assert(await compensation.isChecked())
    await field('AACChannels').selectOption('0')
    assert(await compensation.isDisabled())
    assert(await compensation.isChecked())
    await field('AACChannels').selectOption('2')
    await compensation.uncheck()
  }
  if (capabilities.gpu_tone_mapping) {
    await field('HDRToSDR').check()
    await field('GPUToneMapping').check()
    assert((await page.textContent('#gst-acceleration')).includes(capabilities.gpu_tone_mapping))
    await field('GPUToneMapping').uncheck()
    await field('HDRToSDR').uncheck()
  }
  await field('TranscodeH265').check()
  await field('MaxVideoHeight').selectOption('2160')
  assert.match(await page.textContent('#gst-mode'), /2160p/)
  await page.click('#gst-original')
  assert.equal(await field('TranscodeH265').isChecked(), false)
  await field('Source').selectOption('play')
  await field('AACBitrateKbps').fill('240')
  await field('SegmentDiff').fill('0')
  await field('MaxTasks').fill('9')
  assert.equal(await panel.evaluate(form => form.checkValidity()), false)
  await field('MaxTasks').fill('1')
  await panel.locator('.step-button[aria-controls=num-MaxTasks]:first-child').click()
  assert.equal(await field('MaxTasks').inputValue(), '0')
  assert(await panel.locator('.step-button[aria-controls=num-MaxTasks]:first-child').isDisabled())
  await field('MaxTasks').fill('2')

  // Resetting one tab must leave unsaved inputs in the other untouched.
  await general.click()
  await page.click('#reset')
  await page.click('#confirm-ok')
  await notice('Настройки сброшены')
  const preload = page.locator('#config [name="PreloadCache"]')
  await preload.fill('17')
  await general.press('End')
  assert.equal(await field('AACBitrateKbps').inputValue(), '240')
  await page.click('#gst-save')
  await notice('Настройки GStreamer сохранены')
  const expected = {
    ...initial.config,
    MaxVideoHeight: 2160,
    Source: 'play',
    AACBitrateKbps: 240,
    SegmentDiff: 0,
    MaxTasks: 2,
  }
  if (capabilities.downmix_compensation) expected.DownmixCompensation = false
  assert.deepEqual((await get()).config, expected)
  assert.equal(await preload.inputValue(), '17')
  await page.reload()
  await panel.waitFor()
  assert.equal(await field('MaxVideoHeight').inputValue(), '2160')
  assert.equal(await compensation.isChecked(), false)
  await page.click('#gst-reset')
  await page.click('#confirm-cancel')
  assert.deepEqual((await get()).config, expected)
  await general.click()
  await preload.fill('23')
  await page.click('#tab-gst')
  await page.click('#gst-reset')
  await page.click('#confirm-ok')
  await notice('Настройки GStreamer сброшены')
  assert.deepEqual((await get()).config, initial.defaults)
  assert.equal(await compensation.isChecked(), Boolean(capabilities.downmix_compensation))
  assert.equal(await preload.inputValue(), '23')
  for (const width of [1240, 760, 390, 320]) {
    await page.setViewportSize({ width, height: 820 })
    assert(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth))
  }
  console.log('OK', names.length, 'GStreamer settings, independent tabs, save and reset')
}
